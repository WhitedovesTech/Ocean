//! What Ocean changes on GitHub about pull requests (`GitHubPullRequestApi.ts`,
//! `githubStackActions.ts`, `githubStackRebase.ts`, `mergeMessage.ts`). Each
//! change is sent once: nothing here sends it again after a failure.

use std::{ffi::OsStr, path::Path, sync::LazyLock, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex_lite::Regex;
use serde_json::{Value, json};

use super::*;

/// A node id never changes, so one read serves every later change.
static NODE_IDS: LazyLock<Held<String>> = LazyLock::new(|| Held::new(128));

/// A change of state asked for with `runAction`, already allowed.
pub(crate) struct Change<'a> {
    pub action: &'a str,
    pub number: u64,
    pub stack_number: Option<u64>,
    pub expected_heads: Option<&'a Vec<Value>>,
    pub expected_head_sha: Option<String>,
    pub merge_method: Option<&'a str>,
    pub update_method: Option<&'a str>,
    pub remove_agent_credits: bool,
}

fn stack_refusal(detail: &str) -> Failure {
    Failure::new(Reason::Failed, detail)
}

fn stack_changed() -> Failure {
    stack_refusal("The stack changed. Refresh it before trying again.")
}

fn stack_unsupported() -> Failure {
    stack_refusal("This operation is not supported for this stack.")
}

fn stack_unreadable() -> Failure {
    stack_refusal("GitHub returned an unreadable stack operation response.")
}

fn branch_refusal(detail: String) -> Failure {
    Failure::new(Reason::Failed, detail)
}

/// The summary a change answers with; nothing when GitHub's answer is partial,
/// as the change has been made either way.
fn action_summary(pr: &Value) -> Option<Value> {
    for key in [
        "title",
        "url",
        "headRefName",
        "baseRefName",
        "updatedAt",
        "headRefOid",
    ] {
        pr.get(key)?.as_str()?;
    }
    pr.get("number")?.as_u64()?;
    Some(pr_json::action_summary(pr))
}

// Well past any stack a person reviews; it only stops a base-branch cycle.
const MAX_LAYERS: usize = 30;

/// A pull request's place in the chain of base branches.
struct Layer {
    base: String,
    default_branch: String,
    number: u64,
}

fn layer(raw: &Value) -> Option<Layer> {
    let text = |value: &Value| value.as_str().map(str::to_string);
    Some(Layer {
        number: raw["number"].as_u64()?,
        base: text(&raw["base"]["ref"])?,
        default_branch: text(&raw["base"]["repo"]["default_branch"])?,
    })
}

impl Gh<'_> {
    /// Puts a pull request into a native stack with the open ones below it,
    /// which its base branches name (`githubStackLink.ts`): extends the stack
    /// the layer below tops, or creates one. Null with nothing below it, or on
    /// a host without stacks.
    pub fn link_stack(&self, number: u64) -> Read<Value> {
        match self.join_stack(number) {
            // 404 means this host has no stacks.
            Err(failure) if failure.reason == Reason::NotFound => Ok(Value::Null),
            Err(failure) => Err(failure),
            Ok(Value::Null) => Ok(Value::Null),
            Ok(mut stack) => {
                stack["url"] = json!(format!(
                    "https://{}/{}/stack/{}",
                    self.host, self.repository, stack["number"]
                ));
                Ok(stack)
            }
        }
    }

    fn join_stack(&self, number: u64) -> Read<Value> {
        const OPERATION: &str = "linkPullRequestStack";
        let decoded =
            |raw: &Value| pr_json::stack(raw).map_err(|()| stack_unreadable());
        let stack_of = |number: u64| {
            let path = self.path(&format!("stacks?pull_request={number}"));
            decoded(&self.rest_json(&path, OPERATION)?)
        };
        let made = |path: &str, numbers: &[u64]| {
            let wanted = json!({"pull_requests": numbers.iter().rev().collect::<Vec<_>>()});
            let answer = self.send("POST", &self.path(path), Some(&wanted))?;
            let body = answer.json().ok_or_else(stack_unreadable)?;
            let stack = decoded(&json!([body]))?;
            Ok(stack)
        };

        let own = stack_of(number)?;
        if !own.is_null() {
            return Ok(own);
        }
        let path = self.path(&format!("pulls/{number}"));
        let mut current =
            layer(&self.rest_json(&path, OPERATION)?).ok_or_else(stack_unreadable)?;
        let (owner, _) = self.parts();
        // Top first; sent bottom to top.
        let mut above = vec![number];
        while current.base != current.default_branch {
            let head = percent(&format!("{owner}:{}", current.base));
            let path = self.path(&format!("pulls?state=open&head={head}&per_page=1"));
            let listed = self.rest_json(&path, OPERATION)?;
            let listed = listed.as_array().ok_or_else(stack_unreadable)?;
            let Some(first) = listed.first() else {
                break;
            };
            let below = layer(first).ok_or_else(stack_unreadable)?;
            let stack = stack_of(below.number)?;
            if !stack.is_null() {
                let top = stack["layers"]
                    .as_array()
                    .and_then(|layers| layers.last())
                    .and_then(|layer| layer["number"].as_u64());
                if top != Some(below.number) {
                    return Err(stack_refusal(&format!(
                        "PR #{} already has PR #{} above it in stack #{}, so PR #{number} cannot join that stack.",
                        below.number,
                        top.unwrap_or(number),
                        stack["number"]
                    )));
                }
                return made(&format!("stacks/{}/add", stack["number"]), &above);
            }
            // Stacking only the top would leave the bottom out of every merge.
            if above.len() == MAX_LAYERS {
                return Err(stack_refusal(&format!(
                    "PR #{number} sits on more than {MAX_LAYERS} open PRs, so it was not stacked."
                )));
            }
            above.push(below.number);
            current = below;
        }
        if above.len() < 2 {
            return Ok(Value::Null);
        }
        made("stacks", &above)
    }

    fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Read<Answer> {
        let call = Call {
            method,
            body,
            ..Call::get(path)
        };
        let (answer, held) =
            github_client::call(self.state, self.host, self.repository, self.urgent, call)
                .map_err(|error| self.refused(error))?;
        match answer.status {
            200..=299 => Ok(answer),
            404 => Err(self.missing(&[], false, Some(&held))),
            status => Err(self.answered(status, &rest_messages(&answer), &[])),
        }
    }

    fn mutate(&self, document: (&str, &str), variables: Value, operation: &str) -> Read<Value> {
        self.graphql(document, variables, operation)
    }

    fn node_id(&self, number: u64, operation: &str) -> Read<String> {
        let key = format!("{} {} {number}", self.host, self.repository.to_lowercase());
        if let Some(id) = NODE_IDS.get(&key) {
            return Ok(id);
        }
        let data = self.graphql(
            queries::PULL_REQUEST_NODE_ID,
            self.variables(json!({"number": number})),
            operation,
        )?;
        let id = data["repository"]["pullRequest"]["id"].as_str();
        let id = id.ok_or_else(|| self.missing(&[], false, None))?;
        NODE_IDS.put(key, id.to_string(), Duration::from_secs(86_400));
        Ok(id.to_string())
    }

    /// Changes follow node ids, so an id from another pull request is refused.
    fn require_own(&self, number: u64, subject: &str, operation: &str) -> Read<()> {
        let data = self.graphql(
            queries::PULL_REQUEST_SUBJECT,
            self.variables(json!({"number": number, "subjectId": subject})),
            operation,
        )?;
        let expected = data["repository"]["pullRequest"]["id"].as_str();
        let node = &data["node"];
        let actual = match node["__typename"].as_str() {
            Some("IssueComment") => &node["pullRequest"]["id"],
            Some("PullRequestReviewComment") => &node["reviewCommentPullRequest"]["id"],
            Some("PullRequestReview") => &node["reviewPullRequest"]["id"],
            Some("PullRequestReviewThread") => &node["threadPullRequest"]["id"],
            _ => &node["id"],
        }
        .as_str();
        if expected.is_some() && expected == actual {
            Ok(())
        } else {
            Err(Failure::new(
                Reason::Failed,
                "The named subject did not belong to the named pull request.",
            ))
        }
    }

    pub fn comment(&self, number: u64, body: &str) -> Read<()> {
        let id = self.node_id(number, "commentOnPullRequest")?;
        self.mutate(
            queries::ADD_COMMENT,
            json!({"subjectId": id, "body": body}),
            "commentOnPullRequest",
        )?;
        Ok(())
    }

    pub fn update(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        maintainers: Option<bool>,
    ) -> Read<()> {
        let id = self.node_id(number, "updatePullRequest")?;
        let mut variables = json!({"pullRequestId": id});
        if let Some(maintainers) = maintainers {
            variables["maintainerCanModify"] = json!(maintainers);
        }
        if let Some(title) = title {
            variables["title"] = json!(title);
        }
        if let Some(body) = body {
            variables["body"] = json!(body);
        }
        self.mutate(queries::UPDATE_PULL_REQUEST, variables, "updatePullRequest")?;
        Ok(())
    }

    pub fn update_comment(&self, number: u64, id: &str, kind: &str, body: &str) -> Read<()> {
        self.require_own(number, id, "updateComment")?;
        let document = if kind == "issue-comment" {
            queries::UPDATE_ISSUE_COMMENT
        } else {
            queries::UPDATE_REVIEW_COMMENT
        };
        self.mutate(
            document,
            json!({"commentId": id, "body": body}),
            "updateComment",
        )?;
        Ok(())
    }

    /// `review` is the request GitHub takes.
    pub fn submit_review(&self, number: u64, review: &Value) -> Read<()> {
        let path = self.path(&format!("pulls/{number}/reviews"));
        self.send("POST", &path, Some(review))?;
        Ok(())
    }

    pub fn reply(&self, number: u64, thread: &str, body: &str) -> Read<()> {
        self.require_own(number, thread, "replyToReviewThread")?;
        self.mutate(
            queries::ADD_REVIEW_THREAD_REPLY,
            json!({"threadId": thread, "body": body}),
            "replyToReviewThread",
        )?;
        Ok(())
    }

    pub fn resolve_thread(&self, number: u64, thread: &str, resolved: bool) -> Read<()> {
        const OPERATION: &str = "setReviewThreadResolution";
        self.require_own(number, thread, OPERATION)?;
        let document = if resolved {
            queries::RESOLVE_REVIEW_THREAD
        } else {
            queries::UNRESOLVE_REVIEW_THREAD
        };
        self.mutate(document, json!({"threadId": thread}), OPERATION)?;
        Ok(())
    }

    pub fn react(
        &self,
        number: u64,
        subject: Option<&str>,
        content: &str,
        reacted: bool,
    ) -> Read<()> {
        const OPERATION: &str = "setReaction";
        let subject = match subject {
            Some(subject) => {
                self.require_own(number, subject, OPERATION)?;
                subject.to_string()
            }
            None => self.node_id(number, OPERATION)?,
        };
        let document = if reacted {
            queries::ADD_REACTION
        } else {
            queries::REMOVE_REACTION
        };
        let content = content.to_uppercase().replace('-', "_");
        self.mutate(
            document,
            json!({"subjectId": subject, "content": content}),
            OPERATION,
        )?;
        Ok(())
    }

    pub fn request_reviewers(&self, number: u64, reviewers: &[Value], requested: bool) -> Read<()> {
        let ids = |kind: &str| -> Vec<Value> {
            reviewers
                .iter()
                .filter(|reviewer| reviewer["kind"] == kind)
                .map(|reviewer| reviewer["id"].clone())
                .collect()
        };
        let path = self.path(&format!("pulls/{number}/requested_reviewers"));
        let body = json!({"reviewers": ids("user"), "team_reviewers": ids("team")});
        self.send(
            if requested { "POST" } else { "DELETE" },
            &path,
            Some(&body),
        )?;
        Ok(())
    }

    pub fn set_labels(&self, number: u64, labels: &[&str], applied: bool) -> Read<()> {
        let path = self.path(&format!("issues/{number}/labels"));
        if applied {
            self.send("POST", &path, Some(&json!({"labels": labels})))?;
            return Ok(());
        }
        // One at a time, stopping at the first refusal.
        for label in labels {
            self.send("DELETE", &format!("{path}/{}", percent(label)), None)?;
        }
        Ok(())
    }

    pub fn set_files_viewed(&self, number: u64, files: &[Value]) -> Read<()> {
        const OPERATION: &str = "setPullRequestFilesViewed";
        if files.is_empty() {
            return Ok(());
        }
        let id = self.node_id(number, OPERATION)?;
        // GitHub runs the fields in order, so the last press for a path wins.
        for files in files.chunks(100) {
            let wanted: Vec<Value> = files
                .iter()
                .map(|file| {
                    json!({"pullRequestId": id, "path": file["path"], "viewed": file["viewed"]})
                })
                .collect();
            aliased_change(self, queries::SET_FILE_VIEWED, &wanted, OPERATION)?;
        }
        Ok(())
    }

    /// Runs a change of state, with the summary GitHub answers it with.
    pub fn run_action(&self, change: &Change) -> Read<Option<Value>> {
        let number = change.number;
        match change.action {
            "delete-branch" => self.delete_branch(number).map(|()| None),
            _ if change.stack_number.is_some() => self.stack_change(change),
            "revert" => {
                let id = self.node_id(number, "revertPullRequest")?;
                self.mutate(
                    queries::REVERT_PULL_REQUEST,
                    json!({"pullRequestId": id}),
                    "revertPullRequest",
                )?;
                Ok(None)
            }
            "approve-workflows" => self.approve_workflows(number).map(|()| None),
            "ready" | "draft" | "close" | "reopen" => {
                const OPERATION: &str = "runPullRequestAction";
                let (document, field) = match change.action {
                    "ready" => (
                        queries::MARK_PULL_REQUEST_READY_FOR_REVIEW,
                        "markPullRequestReadyForReview",
                    ),
                    "draft" => (
                        queries::CONVERT_PULL_REQUEST_TO_DRAFT,
                        "convertPullRequestToDraft",
                    ),
                    "close" => (queries::CLOSE_PULL_REQUEST, "closePullRequest"),
                    _ => (queries::REOPEN_PULL_REQUEST, "reopenPullRequest"),
                };
                let id = self.node_id(number, OPERATION)?;
                let data = self.mutate(document, json!({"pullRequestId": id}), OPERATION)?;
                Ok(action_summary(&data[field]["pullRequest"]))
            }
            _ => self.change_with_state(change),
        }
    }

    /// Merging, auto-merge and updating a branch, which the state of the moment
    /// decides the route of.
    fn change_with_state(&self, change: &Change) -> Read<Option<Value>> {
        const OPERATION: &str = "runPullRequestAction";
        let (action, number) = (change.action, change.number);
        let mut variables = self.variables(json!({
            "number": number,
            "headRef": format!("refs/pull/{number}/head"),
        }));
        let document = if self.dot_com() {
            variables["branchRules"] = json!(matches!(action, "merge" | "enable-auto-merge"));
            queries::PULL_REQUEST_ACTION_STATE
        } else {
            queries::PULL_REQUEST_ACTION_STATE_ENTERPRISE
        };
        let answer = self.ask(document, &variables, OPERATION)?;
        if !answer.errors.iter().all(|error| {
            error["type"] == "NOT_FOUND"
                && path_is(error, &["repository", "pullRequest", "baseRef", "compare"])
        }) {
            return Err(self.graphql_failure(&answer.errors, 200, &answer.held));
        }
        let repository = answer.data["repository"].clone();
        let repository = self.found(repository.is_object().then_some(repository))?;
        let state = repository["pullRequest"].clone();
        let state = self.found(state.is_object().then_some(state))?;
        let id = state["id"].clone();
        if action == "disable-auto-merge" {
            if state["isInMergeQueue"] == true {
                let data = self.mutate(
                    queries::DEQUEUE_PULL_REQUEST,
                    json!({"pullRequestId": id}),
                    OPERATION,
                )?;
                return Ok(action_summary(
                    &data["dequeuePullRequest"]["mergeQueueEntry"]["pullRequest"],
                ));
            }
            let data = self.mutate(
                queries::DISABLE_PULL_REQUEST_AUTO_MERGE,
                json!({"pullRequestId": id}),
                OPERATION,
            )?;
            return Ok(action_summary(
                &data["disablePullRequestAutoMerge"]["pullRequest"],
            ));
        }
        if action == "update-branch" {
            if state["baseRef"]["compare"]["behindBy"] == 0 {
                return Ok(None);
            }
            let method = if change.update_method == Some("rebase") {
                "REBASE"
            } else {
                "MERGE"
            };
            let data = self.mutate(
                queries::UPDATE_PULL_REQUEST_BRANCH,
                json!({"pullRequestId": id, "expectedHeadOid": state["headRefOid"],
                       "updateMethod": method}),
                OPERATION,
            )?;
            return Ok(action_summary(
                &data["updatePullRequestBranch"]["pullRequest"],
            ));
        }
        let ready = matches!(
            state["mergeStateStatus"].as_str(),
            Some("CLEAN" | "HAS_HOOKS" | "UNSTABLE")
        );
        let queue = state["isMergeQueueEnabled"] == true;
        if queue && (ready || repository["autoMergeAllowed"] != true) {
            let head = change
                .expected_head_sha
                .as_ref()
                .map_or_else(|| state["headRefOid"].clone(), |sha| json!(sha));
            let data = self.mutate(
                queries::ENQUEUE_PULL_REQUEST,
                json!({"input": {"pullRequestId": id, "expectedHeadOid": head}}),
                OPERATION,
            )?;
            return Ok(action_summary(
                &data["enqueuePullRequest"]["mergeQueueEntry"]["pullRequest"],
            ));
        }
        let capabilities = self.merge_capabilities(&repository, &state)?;
        let branch = state["stack"]["baseRefName"]
            .as_str()
            .or_else(|| state["baseRefName"].as_str())
            .unwrap_or_default();
        let requested = if queue { None } else { change.merge_method };
        let method = merge_method(branch, &capabilities, requested)?;
        let mut body = None;
        let mut read_head = None;
        if !queue && change.remove_agent_credits && method != "rebase" {
            let data = self.graphql(
                queries::PULL_REQUEST_MERGE_MESSAGE,
                self.variables(json!({"number": number, "method": method.to_uppercase()})),
                OPERATION,
            )?;
            let message = data["repository"]["pullRequest"].clone();
            let message = self.found(message.is_object().then_some(message))?;
            // A merge queue writes its own message and ignores any other.
            if message["isMergeQueueEnabled"] != true {
                let text = message["viewerMergeBodyText"].as_str().unwrap_or_default();
                let cleaned = remove_agent_credits(text);
                if cleaned != text {
                    body = Some(cleaned);
                    read_head = message["headRefOid"].as_str().map(str::to_string);
                }
            }
        }
        let auto = queue || (action == "enable-auto-merge" && !ready);
        let mut input = json!({"pullRequestId": id, "mergeMethod": method.to_uppercase()});
        if let Some(head) = change.expected_head_sha.clone().or(read_head) {
            input["expectedHeadOid"] = json!(head);
        }
        if let Some(body) = body {
            input["commitBody"] = json!(body);
        }
        let (document, field) = if auto {
            (
                queries::ENABLE_PULL_REQUEST_AUTO_MERGE,
                "enablePullRequestAutoMerge",
            )
        } else {
            (queries::MERGE_PULL_REQUEST, "mergePullRequest")
        };
        let data = self.mutate(document, json!({"input": input}), OPERATION)?;
        Ok(action_summary(&data[field]["pullRequest"]))
    }

    fn delete_branch(&self, number: u64) -> Read<()> {
        const OPERATION: &str = "deletePullRequestBranch";
        let data = self.graphql(
            queries::PULL_REQUEST_BRANCH_TO_DELETE,
            self.variables(json!({"number": number})),
            OPERATION,
        )?;
        let branch = data["repository"]["pullRequest"].clone();
        let branch = self.found(branch.is_object().then_some(branch))?;
        if branch["state"] == "OPEN" {
            return Err(branch_refusal(format!(
                "Close or merge pull request #{number} before deleting its source branch."
            )));
        }
        let incomplete = || {
            branch_refusal(format!(
                "GitHub did not report a complete source branch for pull request #{number}."
            ))
        };
        let text = |value: &Value| value.as_str().filter(|t| !t.is_empty()).map(str::to_string);
        let repository = text(&branch["headRepository"]["id"]).ok_or_else(incomplete)?;
        let name = text(&branch["headRefName"]).ok_or_else(incomplete)?;
        let head = text(&branch["headRefOid"]).ok_or_else(incomplete)?;
        let protected = || {
            branch_refusal(
                "The source branch is a default or base branch and cannot be deleted here.".into(),
            )
        };
        if branch["baseRefName"] == name.as_str() {
            return Err(protected());
        }
        let reference = format!("refs/heads/{name}");
        let source = self.graphql(
            queries::PULL_REQUEST_SOURCE_BRANCH,
            json!({"repositoryId": repository, "ref": reference}),
            OPERATION,
        )?;
        let node = &source["node"];
        if node["__typename"] != "Repository" {
            return Err(incomplete());
        }
        if node["ref"].is_null() {
            return Ok(());
        }
        if node["defaultBranchRef"].is_null() || node["defaultBranchRef"]["name"] == name.as_str() {
            return Err(protected());
        }
        if node["ref"]["target"]["oid"] != head.as_str() {
            return Err(branch_refusal(
                "The source branch has new commits and was not deleted.".into(),
            ));
        }
        self.mutate(
            queries::DELETE_PULL_REQUEST_BRANCH,
            json!({"input": {"repositoryId": repository, "refUpdates": [{
                "name": reference,
                "beforeOid": head,
                "afterOid": "0000000000000000000000000000000000000000",
            }]}}),
            OPERATION,
        )?;
        Ok(())
    }

    /// Approves the runs that wait on this pull request's head, reading the head
    /// again before each so a new push is never approved unseen.
    fn approve_workflows(&self, number: u64) -> Read<()> {
        let unavailable = || {
            Failure::new(
                Reason::Failed,
                format!("GitHub did not report a complete head revision for #{number}."),
            )
        };
        let complete =
            |core: &Value| core["headSha"].is_string() && core["headRepositoryOwner"].is_string();
        let detail = self.core(number)?;
        if !complete(&detail) {
            return Err(unavailable());
        }
        for run in self.approvals(number, &detail)? {
            let current = self.core(number)?;
            if !complete(&current) {
                return Err(unavailable());
            }
            let same_owner = current["headRepositoryOwner"]
                .as_str()
                .zip(detail["headRepositoryOwner"].as_str())
                .is_some_and(|(a, b)| a.to_lowercase() == b.to_lowercase());
            if current["isCrossRepository"] != detail["isCrossRepository"]
                || current["headSha"] != detail["headSha"]
                || current["headBranch"] != detail["headBranch"]
                || !same_owner
            {
                return Err(Failure::new(
                    Reason::Failed,
                    format!(
                        "The head revision of #{number} changed before its workflows could be approved."
                    ),
                ));
            }
            let waiting = self.approvals(number, &current)?;
            if waiting.iter().any(|found| found["id"] == run["id"]) {
                let path = self.path(&format!("actions/runs/{}/approve", run["id"]));
                self.send("POST", &path, None)?;
            }
        }
        Ok(())
    }

    fn stack_change(&self, change: &Change) -> Read<Option<Value>> {
        const OPERATION: &str = "runPullRequestAction";
        let number = change.number;
        // A stack's auto-merge sits on the layer it was armed on and covers
        // those below.
        if change.action == "disable-auto-merge" {
            let id = self.node_id(number, OPERATION)?;
            let data = self.mutate(
                queries::DISABLE_STACK_AUTO_MERGE,
                json!({"pullRequestId": id}),
                OPERATION,
            )?;
            return Ok(action_summary(
                &data["disablePullRequestAutoMerge"]["pullRequest"],
            ));
        }
        if change.action != "enable-auto-merge" {
            return self.stack_action(change, change.action).map(|_| None);
        }
        let expected = change
            .expected_heads
            .into_iter()
            .flatten()
            .find(|layer| layer["number"] == number)
            .map(|layer| layer["headSha"].clone());
        let armed = self
            .stack_action(change, "enable-auto-merge")
            .and_then(|method| {
                let Some(method) = method else {
                    return Ok(None);
                };
                let id = self.node_id(number, OPERATION)?;
                let mut input = json!({"pullRequestId": id, "mergeMethod": method.to_uppercase(),
                                   "includeStack": true});
                if let Some(head) = &expected {
                    input["expectedHeadOid"] = head.clone();
                }
                let data = self.mutate(
                    queries::ENABLE_PULL_REQUEST_AUTO_MERGE,
                    json!({"input": input}),
                    OPERATION,
                )?;
                Ok(action_summary(
                    &data["enablePullRequestAutoMerge"]["pullRequest"],
                ))
            });
        // Like `gh pr merge --auto`: a stack that can merge now merges.
        match armed {
            Err(failure)
                if failure.reason == Reason::Failed
                    && failure.detail.contains("already mergeable") =>
            {
                self.stack_action(change, "merge").map(|_| None)
            }
            other => other,
        }
    }

    /// Merges or rebases a stack. With `enable-auto-merge`, only checks it and
    /// says which method to arm with.
    fn stack_action(&self, change: &Change, action: &str) -> Read<Option<&'static str>> {
        const OPERATION: &str = "runGitHubStackAction";
        let number = change.number;
        if !matches!(action, "merge" | "update-branch" | "enable-auto-merge") {
            return Err(stack_unsupported());
        }
        let raw = self.rest_json(
            &self.path(&format!("stacks?pull_request={number}")),
            OPERATION,
        )?;
        let stack = pr_json::stack(&raw).map_err(|()| stack_unreadable())?;
        let layers = stack["layers"].as_array().cloned().unwrap_or_default();
        let index = layers.iter().position(|layer| layer["number"] == number);
        let Some(index) = index.filter(|index| {
            change.stack_number == stack["number"].as_u64()
                && (action != "update-branch" || *index == layers.len() - 1)
        }) else {
            return Err(stack_changed());
        };
        let target = &layers[index];
        let affected = if action == "update-branch" {
            &layers[..]
        } else {
            &layers[..=index]
        };
        let open: Vec<&Value> = affected
            .iter()
            .filter(|layer| layer["state"] != "merged")
            .collect();
        if action != "update-branch" && target["state"] != "open" {
            return Err(stack_unsupported());
        }
        let as_expected = change.expected_heads.is_some_and(|expected| {
            let mut numbers: Vec<u64> = expected
                .iter()
                .filter_map(|layer| layer["number"].as_u64())
                .collect();
            numbers.sort_unstable();
            numbers.dedup();
            expected.len() == open.len()
                && numbers.len() == open.len()
                && open.iter().all(|layer| {
                    layer["headSha"].as_str().is_some_and(|sha| {
                        !sha.is_empty()
                            && expected.iter().any(|wanted| {
                                wanted["number"] == layer["number"] && wanted["headSha"] == sha
                            })
                    })
                })
        });
        if !as_expected {
            return Err(stack_changed());
        }
        if open.is_empty() || open.iter().any(|layer| layer["state"] != "open") {
            return Err(stack_unsupported());
        }
        if action == "update-branch" {
            self.require_branch_access(&open)?;
            let first = layers
                .iter()
                .position(|layer| layer == open[0])
                .unwrap_or(0);
            let merged_head = first
                .checked_sub(1)
                .and_then(|below| layers[below]["headSha"].as_str());
            let base = stack["base"].as_str().unwrap_or_default();
            self.cascade_rebase(base, &open, merged_head)?;
            return Ok(None);
        }
        if open.iter().any(|layer| layer["isDraft"] == true) {
            return Err(stack_unsupported());
        }
        let base = stack["base"].as_str().unwrap_or_default();
        let capabilities = self.branch_merge_capabilities(base, None)?;
        let method = merge_method(base, &capabilities, change.merge_method)?;
        if action == "enable-auto-merge" {
            return Ok(Some(method));
        }
        self.merge_stack(number, method, &target["headSha"])?;
        Ok(None)
    }

    fn merge_stack(&self, number: u64, method: &str, head: &Value) -> Read<()> {
        let path = self.path(&format!("pulls/{number}/merge-async"));
        let body = json!({"merge_method": method, "merge_action": "default", "sha": head});
        let decode = |answer: Answer| {
            let result = answer.json().ok_or_else(stack_unreadable)?;
            let known = matches!(
                result["status"].as_str(),
                Some("pending" | "merged" | "enqueued" | "failed")
            );
            if !known || !result["details"].is_object() {
                return Err(stack_unreadable());
            }
            Ok(result)
        };
        let mut result = decode(self.send("PUT", &path, Some(&body))?)?;
        let deadline = Instant::now() + Duration::from_secs(5 * 60);
        let mut attempt = 0;
        while result["status"] == "pending" && Instant::now() < deadline {
            let uuid = result["details"]["uuid"]
                .as_str()
                .ok_or_else(stack_unreadable)?;
            let poll = format!("{path}/{}", percent(uuid));
            std::thread::sleep(Duration::from_millis((1_000 << attempt.min(4)).min(10_000)));
            attempt += 1;
            result = decode(self.rest(&poll, JSON_LIMIT)?)?;
        }
        match result["status"].as_str() {
            Some("pending") => Err(stack_refusal(
                "The merge is still running on GitHub. Check its status there before submitting another request.",
            )),
            Some("failed") => Err(stack_refusal(
                "GitHub refused the stack merge. Check the stack's branch rules and merge requirements.",
            )),
            _ => Ok(()),
        }
    }

    fn require_branch_access(&self, open: &[&Value]) -> Read<()> {
        const OPERATION: &str = "runGitHubStackAction";
        let wanted: Vec<(&str, u64)> = open
            .iter()
            .filter_map(|layer| Some((self.repository, layer["number"].as_u64()?)))
            .collect();
        let answers = aliased(
            self,
            queries::PULL_REQUEST_BRANCH_ACCESS,
            &wanted,
            OPERATION,
        )?;
        for answer in answers {
            let repository = answer.map_err(|_| stack_unreadable())?;
            let pr = &repository["pullRequest"];
            let allowed = pr["headRepository"].is_object()
                && (pr["maintainerCanModify"] == true
                    || pr_json::can_write(&pr["headRepository"]["viewerPermission"]));
            if !allowed {
                return Err(stack_refusal(
                    "You cannot update every branch in this stack. Check write access and fork maintainer permissions before retrying.",
                ));
            }
        }
        Ok(())
    }

    /// Rebases each open layer onto the one below in a throwaway clone and
    /// pushes it, leased to the head the caller saw.
    fn cascade_rebase(&self, base: &str, layers: &[&Value], merged_head: Option<&str>) -> Read<()> {
        let held = github_client::credential(self.state, self.host, Some(self.repository), false)
            .map_err(|error| self.refused(error))?;
        let remote = format!(
            "https://{}/{}.git",
            self.host.trim().to_lowercase(),
            self.repository
        );
        let authorization = format!(
            "AUTHORIZATION: basic {}",
            STANDARD.encode(format!("x-access-token:{}", held.token))
        );
        let directory = std::env::temp_dir().join(format!(
            "ocean-stack-rebase-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let number = |layer: &Value| layer["number"].as_u64().unwrap_or_default();
        let first = number(layers[0]);
        let stopped = |step: &str, number: u64, completed: usize| {
            stack_refusal(&format!(
                "Stack rebase stopped at PR #{number} while {step}. {completed} layers were rebased."
            ))
        };
        std::fs::create_dir(&directory).map_err(|_| stopped("preparing", first, 0))?;
        let header = format!("http.{remote}.extraheader");
        // The token reaches Git through its environment only.
        let env: Vec<(&str, &OsStr)> = [
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_CONFIG_COUNT", "4"),
            ("GIT_CONFIG_KEY_0", &header),
            ("GIT_CONFIG_VALUE_0", &authorization),
            ("GIT_CONFIG_KEY_1", "user.name"),
            ("GIT_CONFIG_VALUE_1", "Ocean"),
            ("GIT_CONFIG_KEY_2", "user.email"),
            ("GIT_CONFIG_VALUE_2", "noreply@ocean.invalid"),
            ("GIT_CONFIG_KEY_3", "commit.gpgsign"),
            ("GIT_CONFIG_VALUE_3", "false"),
        ]
        .iter()
        .map(|(name, value)| (*name, OsStr::new(*value)))
        .collect();
        let result = rebase_in(
            &directory,
            &env,
            &remote,
            base,
            layers,
            merged_head,
            &stopped,
        );
        let _ = std::fs::remove_dir_all(&directory);
        result
    }
}

type Stopped<'a> = dyn Fn(&str, u64, usize) -> Failure + 'a;

fn rebase_in(
    directory: &Path,
    env: &[(&str, &OsStr)],
    remote: &str,
    base: &str,
    layers: &[&Value],
    merged_head: Option<&str>,
    stopped: &Stopped,
) -> Read<()> {
    // Fails on a non-zero exit unless the caller reads the code.
    let git = |args: &[&str], allow_failure: bool| {
        run_git(directory, args, env)
            .filter(|(code, _)| allow_failure || *code == 0)
            .ok_or(())
    };
    let number = |layer: &Value| layer["number"].as_u64().unwrap_or_default();
    let field = |layer: &Value, key: &str| layer[key].as_str().unwrap_or_default().to_string();
    let first = number(layers[0]);
    git(&["init", "--quiet"], false).map_err(|_| stopped("preparing", first, 0))?;
    git(&["remote", "add", "origin", remote], false).map_err(|_| stopped("preparing", first, 0))?;
    let mut specs = vec![format!("+refs/heads/{base}:refs/remotes/origin/{base}")];
    specs.extend(layers.iter().map(|layer| {
        let branch = field(layer, "headBranch");
        format!("+refs/heads/{branch}:refs/remotes/origin/{branch}")
    }));
    let mut fetch = vec!["fetch", "--quiet", "--no-tags", "origin"];
    fetch.extend(specs.iter().map(String::as_str));
    git(&fetch, false).map_err(|_| stopped("fetching", first, 0))?;

    let mut parent_old = format!("origin/{base}");
    let mut parent_new = parent_old.clone();
    let first_head = field(layers[0], "headSha");
    let merged_parent = match merged_head {
        Some(merged) => {
            let ancestor = git(&["merge-base", "--is-ancestor", merged, &first_head], true)
                .map_err(|_| stopped("reading the fork point", first, 0))?;
            (ancestor.0 == 0).then(|| merged.to_string())
        }
        None => None,
    };
    for (index, layer) in layers.iter().enumerate() {
        let (number, head, branch) = (
            number(layer),
            field(layer, "headSha"),
            field(layer, "headBranch"),
        );
        let upstream = match (&merged_parent, index) {
            (Some(parent), 0) => parent.clone(),
            (None, 0) => git(&["merge-base", &parent_old, &head], false)
                .map_err(|_| stopped("reading the fork point", number, index))?
                .1
                .trim()
                .to_string(),
            _ => parent_old.clone(),
        };
        git(&["checkout", "--quiet", "--detach", &head], false)
            .map_err(|_| stopped("checking out", number, index))?;
        let rebase = git(
            &["rebase", "--quiet", "--onto", &parent_new, &upstream],
            true,
        )
        .map_err(|_| stopped("rebasing", number, index))?;
        if rebase.0 != 0 {
            let unmerged = git(&["ls-files", "--unmerged"], true)
                .is_ok_and(|found| !found.1.trim().is_empty());
            let _ = git(&["rebase", "--abort"], true);
            return Err(if unmerged {
                stack_refusal(&format!(
                    "PR #{number} conflicts with the layer below it. {index} layers were rebased; resolve #{number} with `gh stack rebase` and push."
                ))
            } else {
                stopped("rebasing", number, index)
            });
        }
        let rebased = git(&["rev-parse", "HEAD"], false)
            .map_err(|_| stopped("rebasing", number, index))?
            .1
            .trim()
            .to_string();
        if rebased != head {
            let lease = format!("--force-with-lease=refs/heads/{branch}:{head}");
            let update = format!("{rebased}:refs/heads/{branch}");
            git(&["push", "--quiet", &lease, "origin", &update], false)
                .map_err(|_| stopped("pushing", number, index))?;
        }
        parent_old = head;
        parent_new = rebased;
    }
    Ok(())
}

/// Runs `git` itself for up to two minutes and returns its exit code and
/// output. `None` when it did not run to an end.
fn run_git(directory: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Option<(i32, String)> {
    let output = ocean_git::run_process_git_with_options(
        "pull request stack",
        directory,
        args,
        ocean_git::ProcessGitOptions {
            envs: env,
            timeout: Some(Duration::from_secs(120)),
            max_output_bytes: 1_000_000,
            cut_at_limit: true,
            // Git's words can quote the remote, so none are kept.
            discard_stderr: true,
            cancel: None,
            on_line: None,
        },
    )
    .ok()?;
    Some((output.code, output.stdout_lossy()))
}

fn merge_method(branch: &str, capabilities: &Value, requested: Option<&str>) -> Read<&'static str> {
    let allowed: Vec<&'static str> = ["merge", "squash", "rebase"]
        .into_iter()
        .filter(|method| capabilities[*method] == true)
        .collect();
    let found = match requested {
        None => allowed.first().copied(),
        Some(wanted) => allowed.iter().copied().find(|method| *method == wanted),
    };
    found.ok_or_else(|| {
        let detail = if allowed.is_empty() {
            format!("No merge method is allowed for {branch}.")
        } else {
            format!(
                "The {} merge method is unavailable for {branch}. Allowed methods: {}.",
                requested.unwrap_or("undefined"),
                allowed.join(", ")
            )
        };
        Failure::new(Reason::Failed, detail)
    })
}

/// A co-author trailer naming a coding agent.
fn credits_agent(text: &str) -> bool {
    const EMAILS: [&str; 7] = [
        "noreply@anthropic.com",
        "claude@anthropic.com",
        "noreply@openai.com",
        "codex@openai.com",
        "cursoragent@cursor.com",
        "copilot@github.com",
        "noreply@github.com",
    ];
    let prefix = "co-authored-by:";
    let named = text
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix));
    let Some(start) = text
        .rfind('<')
        .filter(|start| named && text.ends_with('>') && *start >= prefix.len())
    else {
        return false;
    };
    let email = text[start + 1..text.len() - 1].to_lowercase();
    // GitHub writes Copilot's trailer with its bot account's numbered address.
    let bot = email
        .strip_suffix("+copilot@users.noreply.github.com")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    if bot {
        return true;
    }
    // GitHub's generic address is also used by people, so it needs the name.
    EMAILS.contains(&email.as_str())
        && (email != "noreply@github.com"
            || matches!(
                text[prefix.len()..start].trim().to_lowercase().as_str(),
                "copilot" | "github copilot"
            ))
}

/// A merge message without the lines that credit a coding agent. Fenced and
/// indented code stays as written.
fn remove_agent_credits(message: &str) -> String {
    static PATTERNS: LazyLock<Option<[Regex; 3]>> = LazyLock::new(|| {
        Some([
            Regex::new(r"^ {0,3}(`{3,}|~{3,})([^\r\n]*)$").ok()?,
            Regex::new(r"(?i)\[([^\[\]\r\n]+)\]\(https://(?:claude\.ai|claude\.com|www\.anthropic\.com|chatgpt\.com|openai\.com|cursor\.com|github\.com|opencode\.ai|x\.ai|antigravity\.google)(?:/[^\s)\[\]]*)?\)").ok()?,
            Regex::new(r"(?i)^(?:\x{1F916}\s*)?generated (?:with|by)\s+(?:claude(?: code)?|codex|cursor|github copilot|copilot|opencode|grok|antigravity)[.!]?$").ok()?,
        ])
    });
    let Some([delimiter, link, generated]) = PATTERNS.as_ref() else {
        return message.to_string();
    };
    let mut fence: Option<String> = None;
    let mut removed = false;
    let mut lines: Vec<&str> = message
        .split_inclusive('\n')
        .filter(|raw| {
            let line = raw.strip_suffix('\n').unwrap_or(raw);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.starts_with("    ") || line.starts_with('\t') {
                return true;
            }
            if let Some(found) = delimiter.captures(line) {
                let marker = found.get(1).map_or("", |m| m.as_str());
                let rest = found.get(2).map_or("", |m| m.as_str());
                match &fence {
                    None => {
                        if marker.starts_with('~') || !rest.contains('`') {
                            fence = Some(marker.to_string());
                        }
                    }
                    Some(open) => {
                        if marker.starts_with(&open[..1])
                            && marker.len() >= open.len()
                            && rest.trim_matches([' ', '\t']).is_empty()
                        {
                            fence = None;
                        }
                    }
                }
                return true;
            }
            if fence.is_some() {
                return true;
            }
            let text = line.trim();
            let text = text
                .strip_prefix(['-', '*'])
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map_or(text, str::trim_start);
            if !credits_agent(text) && !generated.is_match(&link.replace_all(text, "$1")) {
                return true;
            }
            removed = true;
            false
        })
        .collect();
    if !removed {
        return message.to_string();
    }
    while lines.len() > 1
        && lines
            .last()
            .is_some_and(|line| line.trim_end_matches(['\r', '\n', ' ', '\t']).is_empty())
    {
        lines.pop();
    }
    let joined = lines.concat();
    let joined = joined.strip_suffix('\n').unwrap_or(&joined);
    joined.strip_suffix('\r').unwrap_or(joined).to_string()
}

#[cfg(test)]
mod tests {
    use super::remove_agent_credits;

    #[test]
    fn a_merge_message_loses_only_agent_credits() {
        let message = "Fix it\n\n```\nCo-authored-by: Claude <noreply@anthropic.com>\n```\n\
            \u{1F916} Generated with [Claude Code](https://claude.com/claude-code)\n\n\
            Co-authored-by: Claude <noreply@anthropic.com>\n\
            Co-authored-by: Ana <noreply@github.com>\n";
        assert_eq!(
            remove_agent_credits(message),
            "Fix it\n\n```\nCo-authored-by: Claude <noreply@anthropic.com>\n```\n\n\
             Co-authored-by: Ana <noreply@github.com>"
        );
    }
}
