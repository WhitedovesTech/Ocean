//! Routes the pull request, issue and source control requests. A payload the
//! contract refuses is a defect in Node, so it is checked here. These wait on
//! GitHub and Git, so they run apart from the server's short reads.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use ocean_contracts::generated_contracts::rpc;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::{
    issue_trackers, issues, linked_threads, pr_service, pull_request_checkout, source_control,
    state::AppState,
};

pub(crate) enum Reply {
    Done(Result<Value, Value>),
    Invalid,
}

type Handler = fn(&Arc<AppState>, &str, &Value) -> Result<Value, Value>;

/// Node sends no more than eight GitHub requests at once.
static RUNNING: Semaphore = Semaphore::const_new(8);

fn fits<T: DeserializeOwned>(payload: &Value) -> bool {
    T::deserialize(payload).is_ok()
}

pub(crate) fn handles(tag: &str) -> bool {
    [
        "issueTrackers.",
        "issues.",
        "sourceControl.",
        "pullRequests.",
        "git.",
    ]
    .iter()
    .any(|prefix| tag.starts_with(prefix) && route(tag, &Value::Null).is_some())
}

fn route(tag: &str, payload: &Value) -> Option<(bool, Handler)> {
    macro_rules! to {
        ($request:ident, $handler:expr) => {
            Some((fits::<rpc::$request>(payload), $handler as Handler))
        };
    }
    let trackers: Handler = |state, tag, payload| issue_trackers::answer(state, tag, payload);
    let linked: Handler = |state, tag, payload| linked_threads::answer(state, tag, payload);
    let hosts = source_control::answer;
    let tracked: Handler = |state, tag, payload| issues::answer(state, tag, payload);
    let pulls: Handler = pr_service::answer;
    let checkouts: Handler = pull_request_checkout::answer;
    match tag {
        "git.resolvePullRequest" => to!(git_resolvePullRequest_Request, checkouts),
        "git.preparePullRequestThread" => {
            to!(git_preparePullRequestThread_Request, checkouts)
        }
        "pullRequests.list" => to!(pullRequests_list_Request, pulls),
        "pullRequests.listStats" => to!(pullRequests_listStats_Request, pulls),
        "pullRequests.filterOptions" => to!(pullRequests_filterOptions_Request, pulls),
        "pullRequests.routing" => to!(pullRequests_routing_Request, pulls),
        "pullRequests.routingIdentity" => to!(pullRequests_routingIdentity_Request, pulls),
        "pullRequests.summary" => to!(pullRequests_summary_Request, pulls),
        "pullRequests.stack" => to!(pullRequests_stack_Request, pulls),
        "pullRequests.detail" => to!(pullRequests_detail_Request, pulls),
        "pullRequests.preview" => to!(pullRequests_preview_Request, pulls),
        "pullRequests.checks" => to!(pullRequests_checks_Request, pulls),
        "pullRequests.activity" => to!(pullRequests_activity_Request, pulls),
        "pullRequests.artifacts" => to!(pullRequests_artifacts_Request, pulls),
        "pullRequests.reviewGuide" => to!(pullRequests_reviewGuide_Request, pulls),
        "pullRequests.generateReviewGuide" => {
            to!(pullRequests_generateReviewGuide_Request, pulls)
        }
        "pullRequests.threadComments" => to!(pullRequests_threadComments_Request, pulls),
        "pullRequests.diffFileContents" => to!(pullRequests_diffFileContents_Request, pulls),
        "pullRequests.filesViewed" => to!(pullRequests_filesViewed_Request, pulls),
        "pullRequests.changeBreakdown" => to!(pullRequests_changeBreakdown_Request, pulls),
        "pullRequests.reviewerCandidates" => to!(pullRequests_reviewerCandidates_Request, pulls),
        "pullRequests.labelCandidates" => to!(pullRequests_labelCandidates_Request, pulls),
        "pullRequests.runAction" => to!(pullRequests_runAction_Request, pulls),
        "pullRequests.update" => to!(pullRequests_update_Request, pulls),
        "pullRequests.comment" => to!(pullRequests_comment_Request, pulls),
        "pullRequests.updateComment" => to!(pullRequests_updateComment_Request, pulls),
        "pullRequests.submitReview" => to!(pullRequests_submitReview_Request, pulls),
        "pullRequests.replyToThread" => to!(pullRequests_replyToThread_Request, pulls),
        "pullRequests.setThreadResolution" => {
            to!(pullRequests_setThreadResolution_Request, pulls)
        }
        "pullRequests.setReaction" => to!(pullRequests_setReaction_Request, pulls),
        "pullRequests.requestReviewers" => to!(pullRequests_requestReviewers_Request, pulls),
        "pullRequests.setLabels" => to!(pullRequests_setLabels_Request, pulls),
        "pullRequests.setFilesViewed" => to!(pullRequests_setFilesViewed_Request, pulls),
        "issueTrackers.list" => Some((true, trackers)),
        "issueTrackers.connect" => to!(issueTrackers_connect_Request, trackers),
        "issueTrackers.bindProject" => to!(issueTrackers_bindProject_Request, trackers),
        "issues.linkedThreads" => to!(issues_linkedThreads_Request, linked),
        "issues.list" => to!(issues_list_Request, tracked),
        "issues.summaries" => to!(issues_summaries_Request, tracked),
        "issues.detail" => to!(issues_detail_Request, tracked),
        "issues.comments" => to!(issues_comments_Request, tracked),
        "issues.templates" => to!(issues_templates_Request, tracked),
        "issues.candidates" => to!(issues_candidates_Request, tracked),
        "issues.create" => to!(issues_create_Request, tracked),
        "issues.comment" => to!(issues_comment_Request, tracked),
        "issues.update" => to!(issues_update_Request, tracked),
        "issues.setState" => to!(issues_setState_Request, tracked),
        "issues.react" => to!(issues_react_Request, tracked),
        "pullRequests.linkedThreads" => to!(pullRequests_linkedThreads_Request, linked),
        "pullRequests.invalidate" => to!(pullRequests_invalidate_Request, linked),
        "pullRequests.reportState" => to!(pullRequests_reportState_Request, linked),
        "sourceControl.lookupRepository" => to!(sourceControl_lookupRepository_Request, hosts),
        "sourceControl.cloneRepository" => to!(sourceControl_cloneRepository_Request, hosts),
        "sourceControl.publishRepository" => to!(sourceControl_publishRepository_Request, hosts),
        "sourceControl.publishHost" => to!(sourceControl_publishHost_Request, hosts),
        "sourceControl.signInStart" => to!(sourceControl_signInStart_Request, hosts),
        "sourceControl.signInWait" => to!(sourceControl_signInWait_Request, hosts),
        "sourceControl.signInCancel" => to!(sourceControl_signInCancel_Request, hosts),
        "sourceControl.appAccess" => to!(sourceControl_appAccess_Request, hosts),
        "sourceControl.starred" => to!(sourceControl_starred_Request, hosts),
        "sourceControl.star" => to!(sourceControl_star_Request, hosts),
        _ => None,
    }
}

/// The strings the contract trims, then those it only refuses when blank.
/// `*` stands for every member.
fn strings(tag: &str) -> (&'static [&'static str], &'static [&'static str]) {
    const REFERENCE: &[&str] = &[
        "reference.projectId",
        "reference.host",
        "reference.repository",
        "reference.expectedAccountId",
    ];
    match tag {
        "issueTrackers.connect" => (&["token", "accountId", "fields.*"], &[]),
        "issueTrackers.bindProject" => (
            &[
                "projectId",
                "accountId",
                "binding.tracker",
                "binding.accountId",
                "binding.scope",
                "binding.additionalScopes.*",
            ],
            &[],
        ),
        "issues.linkedThreads" => (&["tracker", "host", "scope", "key"], &[]),
        name if name.starts_with("issues.") => (
            &[
                "projectId",
                "excludeProjectIds.*",
                "tracker",
                "host",
                "scope",
                "key",
                "keys.*",
                "cursor",
                "title",
                "state",
                "labels.*",
                "assignees.*",
                "assignee",
                "query",
                "subjectId",
            ],
            &[],
        ),
        "pullRequests.linkedThreads" => (
            &["projectId", "host", "repository", "expectedAccountId"],
            &[],
        ),
        "pullRequests.invalidate" | "pullRequests.reportState" => (REFERENCE, &[]),
        name if name.starts_with("pullRequests.") => (
            &[
                "projectId",
                "projectIds.*",
                "host",
                "repository",
                "expectedAccountId",
                "query",
                "threadId",
                "cursor",
                "cursors.*",
                "commit",
                "headSha",
                "filters.author",
                "filters.labels.*.*",
                "filters.excludedLabels.*",
                "refs.*.projectId",
                "refs.*.host",
                "refs.*.repository",
                "refs.*.expectedAccountId",
                "expectedHeadSha",
                "expectedStackHeads.*.headSha",
                "commentId",
                "subjectId",
                "title",
                "reviewers.*.id",
                "labels.*",
                "comments.*.path",
                "comments.*.oldPath",
                "files.*.revision",
            ],
            &[],
        ),
        "git.resolvePullRequest" => (&["reference"], &["cwd"]),
        "git.preparePullRequestThread" => (&["reference", "threadId"], &["cwd"]),
        "sourceControl.lookupRepository" => (&["repository"], &["cwd"]),
        "sourceControl.cloneRepository" => (&["repository", "remoteUrl", "destinationPath"], &[]),
        "sourceControl.publishRepository" => {
            (&["repository", "expectedHost", "remoteName"], &["cwd"])
        }
        "sourceControl.publishHost" => (&[], &["cwd"]),
        _ => (&["host", "repository"], &[]),
    }
}

/// Visits each string at `path`; `false` when one is blank.
fn each(value: &mut Value, path: &str, trim: bool) -> bool {
    if path.is_empty() {
        return match value {
            Value::String(text) if text.trim().is_empty() => false,
            Value::String(text) => {
                if trim {
                    *text = text.trim().to_string();
                }
                true
            }
            _ => true,
        };
    }
    let (name, rest) = path.split_once('.').unwrap_or((path, ""));
    match value {
        Value::Object(members) if name == "*" => {
            members.values_mut().all(|member| each(member, rest, trim))
        }
        Value::Array(members) if name == "*" => {
            members.iter_mut().all(|member| each(member, rest, trim))
        }
        Value::Object(members) => members
            .get_mut(name)
            .is_none_or(|member| each(member, rest, trim)),
        _ => true,
    }
}

/// The lengths the contract allows a change.
fn within_limits(tag: &str, payload: &Value) -> bool {
    let short = |value: &Value, most: usize| {
        value
            .as_str()
            .is_none_or(|text| text.encode_utf16().count() <= most)
    };
    let written = |value: &Value| value.as_str() != Some("") && short(value, 65_536);
    let some = |value: &Value, least: usize, most: usize| {
        value
            .as_array()
            .is_none_or(|items| (least..=most).contains(&items.len()))
    };
    match tag {
        "pullRequests.comment" | "pullRequests.replyToThread" | "pullRequests.updateComment" => {
            written(&payload["body"])
        }
        "pullRequests.update" => short(&payload["title"], 1_024) && short(&payload["body"], 65_536),
        "pullRequests.submitReview" => {
            short(&payload["body"], 65_536)
                && payload["comments"]
                    .as_array()
                    .is_none_or(|all| all.iter().all(|comment| written(&comment["body"])))
        }
        "pullRequests.requestReviewers" => some(&payload["reviewers"], 1, 25),
        "pullRequests.setLabels" => some(&payload["labels"], 1, 25),
        "pullRequests.setFilesViewed" => {
            some(&payload["files"], 0, 500)
                && payload["files"].as_array().is_none_or(|files| {
                    files.iter().all(|file| {
                        file["path"].as_str() != Some("") && short(&file["path"], 4_096)
                    })
                })
        }
        _ => true,
    }
}

/// The payload as Node's contract decodes it.
fn decode(tag: &str, mut payload: Value) -> Option<Value> {
    let (trimmed, plain) = strings(tag);
    let fine = trimmed.iter().all(|path| each(&mut payload, path, true))
        && plain.iter().all(|path| each(&mut payload, path, false));
    // A pull request number is a positive integer.
    let number = if payload["reference"].is_object() {
        &payload["reference"]["number"]
    } else {
        &payload["number"]
    };
    let limit = &payload["limit"];
    let most = match tag {
        "issues.list" => 200,
        _ => 500,
    };
    let fine = fine
        && (!matches!(tag, "issues.list" | "pullRequests.list")
            || limit.is_null()
            || limit.as_u64().is_some_and(|n| (1..=most).contains(&n)));
    let positive = |value: &Value| value.is_null() || value.as_u64().is_some_and(|n| n > 0);
    let listed = payload["refs"].as_array();
    let fine = fine
        && positive(&payload["page"])
        && listed.is_none_or(|refs| {
            refs.len() <= 500 && refs.iter().all(|reference| positive(&reference["number"]))
        })
        && payload["projectIds"]
            .as_array()
            .is_none_or(|ids| ids.len() <= 100)
        && positive(&payload["stackNumber"])
        && within_limits(tag, &payload);
    (fine && (number.is_null() || number.as_u64().is_some_and(|n| n > 0))).then_some(payload)
}

/// Set when the request's task is dropped, which is how a caller's interrupt or
/// closed socket reaches work already on a blocking thread.
struct Gone(Arc<AtomicBool>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Answers a request `handles` accepts.
pub(crate) async fn answer(state: Arc<AppState>, tag: String, payload: Value) -> Reply {
    let Some((valid, run)) = route(&tag, &payload) else {
        return Reply::Invalid;
    };
    let Some(payload) = valid.then(|| decode(&tag, payload)).flatten() else {
        return Reply::Invalid;
    };
    // A sign-in is waited for as long as the person takes, so it holds no slot.
    let _slot = if tag == "sourceControl.signInWait" {
        None
    } else {
        RUNNING.acquire().await.ok()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let _gone = Gone(Arc::clone(&stop));
    let done = tokio::task::spawn_blocking(move || {
        if tag == "sourceControl.cloneRepository" {
            source_control::clone_repository(&state, &payload, &stop)
        } else {
            run(&state, &tag, &payload)
        }
    })
    .await;
    Reply::Done(done.unwrap_or_else(|_| {
        Err(json!({"_tag": "EnvironmentInternalError", "message": "The request failed."}))
    }))
}

/// `POST /api/pull-requests/diff`, the one read that goes over HTTP.
pub(crate) async fn diff(state: Arc<AppState>, payload: Value) -> Reply {
    let fine = fits::<rpc::pullRequests_detail_Request>(&payload)
        && ["cursor", "commit", "path"].iter().all(|key| {
            payload[*key].is_null() || payload[*key].as_str().is_some_and(|t| !t.is_empty())
        });
    let Some(payload) = fine.then(|| decode("pullRequests.diff", payload)).flatten() else {
        return Reply::Invalid;
    };
    let _slot = RUNNING.acquire().await.ok();
    let done = tokio::task::spawn_blocking(move || pr_service::diff(&state, &payload)).await;
    Reply::Done(done.unwrap_or_else(|_| {
        Err(json!({"_tag": "EnvironmentInternalError", "message": "The request failed."}))
    }))
}
