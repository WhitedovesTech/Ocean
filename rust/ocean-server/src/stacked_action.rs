//! `git.runStackedAction`: an optional feature branch, a commit, a push and a
//! pull request, one after another, with each step told as it happens. Node's
//! `GitManager.runStackedAction`.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ocean_contracts::generated_contracts::rpc;
use ocean_git::{
    refs,
    status::{
        commit::{Call, CommitInput, CommitProgress, commit, prepare_commit_context},
        push::{Pushed, push_current_branch, push_target},
    },
};
use ocean_providers::scm_prompt::{self, CommitPrompt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Handle;

use crate::{git, pull_request_open, state::AppState};

const SHORT_SHA: usize = 7;
const TOAST_DESCRIPTION: usize = 72;
const PROGRESS_TEXT: usize = 500;

/// Tells the running action to stop when whoever waits for it is gone.
#[derive(Default)]
pub(crate) struct CancelOnDrop(Arc<AtomicBool>);

impl CancelOnDrop {
    pub(crate) fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Why the action stopped, as the client's error and the words shown for it.
pub(crate) struct Stopped {
    pub error: Value,
    pub message: String,
}

impl Stopped {
    pub(crate) fn manager(
        operation: &str,
        cwd: &str,
        reason: Option<&str>,
        detail: impl Into<String>,
    ) -> Self {
        let detail = detail.into();
        let mut error = json!({
            "_tag": "GitManagerError",
            "operation": operation,
            "cwd": cwd,
            "detail": detail,
        });
        if let Some(reason) = reason {
            error["reason"] = json!(reason);
        }
        Self {
            error,
            message: format!("Git manager failed in {operation}: {detail}"),
        }
    }

    pub(crate) fn text(operation: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self {
            error: json!({
                "_tag": "TextGenerationError",
                "operation": operation,
                "detail": detail,
            }),
            message: format!("Text generation failed in {operation}: {detail}"),
        }
    }
}

impl From<refs::Failed> for Stopped {
    fn from(failure: refs::Failed) -> Self {
        let reason = failure
            .reason
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        let message = format!(
            "Git command failed in {} ({}): {}{reason}",
            failure.operation, failure.cwd, failure.detail
        );
        let mut error = serde_json::to_value(&failure).unwrap_or(Value::Null);
        error["_tag"] = json!("GitCommandError");
        Self { error, message }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    action_id: String,
    cwd: String,
    action: String,
    commit_message: Option<String>,
    #[serde(default)]
    feature_branch: bool,
    expected_branch: Option<String>,
    file_paths: Option<Vec<String>>,
    thread_id: Option<String>,
    project_id: Option<String>,
}

impl Input {
    fn commits(&self) -> bool {
        matches!(
            self.action.as_str(),
            "commit" | "commit_push" | "commit_push_pr"
        )
    }

    fn wants_pull_request(&self) -> bool {
        matches!(self.action.as_str(), "create_pr" | "commit_push_pr")
    }
}

/// The strings the contract trims.
const TRIMMED: [&str; 4] = ["actionId", "commitMessage", "threadId", "projectId"];

fn trimmed(payload: &Value) -> Value {
    let mut payload = payload.clone();
    for name in TRIMMED {
        if let Some(Value::String(text)) = payload.get_mut(name) {
            *text = text.trim().to_string();
        }
    }
    payload
}

/// Whether the contract takes this payload.
pub(crate) fn accepts(payload: &Value) -> bool {
    let blank = |name: &str| {
        payload[name]
            .as_str()
            .is_some_and(|text| text.trim().is_empty())
    };
    let files = &payload["filePaths"];
    rpc::git_runStackedAction_Request::deserialize(trimmed(payload)).is_ok()
        && !TRIMMED
            .iter()
            .chain(&["cwd", "expectedBranch"])
            .any(|name| blank(name))
        && payload["commitMessage"]
            .as_str()
            .is_none_or(|text| text.trim().encode_utf16().count() <= 10_000)
        && files.as_array().is_none_or(|files| !files.is_empty())
}

/// Where a model's answers and the settings that pick the model come from.
pub(crate) struct Writer {
    pub selection: Value,
    pub style: Value,
}

struct Action<'a> {
    state: &'a Arc<AppState>,
    runtime: &'a Handle,
    input: Input,
    cancel: &'a Arc<AtomicBool>,
    emit: &'a (dyn Fn(Value) + Sync),
}

impl Action<'_> {
    fn event(&self, mut event: Value) {
        event["actionId"] = json!(self.input.action_id);
        event["cwd"] = json!(self.input.cwd);
        event["action"] = json!(self.input.action);
        (self.emit)(event);
    }

    fn phase(&self, phase: &str, label: &str) {
        self.event(json!({"kind": "phase_started", "phase": phase, "label": label}));
    }

    fn cancelled(&self) -> Result<(), Stopped> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Stopped::manager(
                "runStackedAction",
                &self.input.cwd,
                None,
                "The action was cancelled.",
            ));
        }
        Ok(())
    }

    /// One reply from the writer's model in the shape of `schema`.
    fn ask(
        &self,
        operation: &str,
        source: &str,
        writer: &Writer,
        prompt: &str,
        schema: &str,
    ) -> Result<Value, Stopped> {
        let Some(chat) = &self.state.chat else {
            return Err(Stopped::text(operation, "No provider can write text."));
        };
        let request = json!({
            "cwd": self.input.cwd,
            "modelSelection": writer.selection,
            "threadSource": source,
        });
        let answer = self.runtime.block_on(async {
            tokio::select! {
                answer = chat.engine.generate_text(&request, prompt, schema) => answer,
                () = cancellation(self.cancel) => Err("The action was cancelled.".to_string()),
            }
        });
        answer.map_err(|detail| Stopped::text(operation, detail))
    }
}

async fn cancellation(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One action at a time in a checkout.
fn checkout_lock(cwd: &str) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = LazyLock::new(Mutex::default);
    let root = refs::checkout_root(cwd).unwrap_or_else(|| cwd.to_string());
    LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(root)
        .or_default()
        .clone()
}

/// The last words of the branch and pull request steps a result reports.
struct Steps {
    branch: Value,
    commit: Value,
    push: Value,
    pr: Value,
    index_sync_failed: bool,
}

/// Carries out one action, telling `emit` each step. Blocking.
pub(crate) fn run(
    state: &Arc<AppState>,
    runtime: &Handle,
    payload: &Value,
    cancel: &Arc<AtomicBool>,
    emit: &(dyn Fn(Value) + Sync),
) -> Result<(), Value> {
    let input: Input = serde_json::from_value(trimmed(payload))
        .map_err(|_| json!({"_tag": "GitManagerError", "operation": "runStackedAction"}))?;
    let cwd = input.cwd.clone();
    let workflow = "GitWorkflowService.runStackedAction";
    if refs::require_repository(workflow, &cwd).is_err() {
        let detail = "Failed to resolve the VCS driver for this Git workflow.";
        return Err(Stopped::manager(workflow, &cwd, None, detail).error);
    }
    let action = Action {
        state,
        runtime,
        input,
        cancel,
        emit,
    };
    let phase = Mutex::new(None::<&'static str>);
    let created = Mutex::new(None::<String>);
    let done = action.perform(&phase, &created);
    // A branch or commit can land before a later step fails.
    git::refresh_status_detached(state, &cwd);
    match done {
        Ok(result) => {
            action.event(json!({"kind": "action_finished", "result": result}));
            Ok(())
        }
        Err(stopped) => {
            let mut event = json!({
                "kind": "action_failed",
                "phase": *phase.lock().unwrap_or_else(PoisonError::into_inner),
                "message": stopped.message,
            });
            if let Some(branch) = created
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
            {
                event["createdBranch"] = json!(branch);
            }
            action.event(event);
            Err(stopped.error)
        }
    }
}

struct Suggestion {
    subject: String,
    body: String,
    branch: Option<String>,
}

/// A message the person typed.
fn custom_message(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return None;
    }
    let (first, rest) = normalized.split_once('\n').unwrap_or((normalized, ""));
    Some((first.trim().to_string(), rest.trim().to_string()))
}

fn feature_branch_name(raw: &str) -> String {
    let fragment = crate::launch_worktree::branch_fragment(raw);
    if fragment.contains('/') {
        fragment
    } else {
        format!("feature/{fragment}")
    }
}

/// `preferred`, numbered until no branch has or lies under the name.
fn free_branch_name(existing: &[String], preferred: &str) -> String {
    let preferred = preferred.trim();
    let base = feature_branch_name(if preferred.is_empty() {
        "feature/update"
    } else {
        preferred
    });
    let taken: HashSet<String> = existing.iter().map(|name| name.to_lowercase()).collect();
    let parts: Vec<&str> = base.split('/').collect();
    let mut resolved = String::new();
    for (index, part) in parts.iter().enumerate() {
        let wanted = if resolved.is_empty() {
            (*part).to_string()
        } else {
            format!("{resolved}/{part}")
        };
        // A leaf cannot take a name that other branches lie under.
        let parent = |name: &str| {
            index == parts.len() - 1 && taken.iter().any(|at| at.starts_with(&format!("{name}/")))
        };
        let mut candidate = wanted.clone();
        let mut suffix = 2;
        while taken.contains(&candidate) || parent(&candidate) {
            candidate = format!("{wanted}-{suffix}");
            suffix += 1;
        }
        resolved = candidate;
    }
    resolved
}

fn limit_context(value: &str, max: usize) -> String {
    let mut used = 0;
    for (at, character) in value.char_indices() {
        used += character.len_utf16();
        if used > max {
            return format!("{}\n\n[truncated]", &value[..at]);
        }
    }
    value.to_string()
}

/// A backstop for models that ignore the preset's lowercase instruction.
fn lowercase_description(subject: String) -> String {
    let Some(at) = subject.find(": ") else {
        return subject;
    };
    let (prefix, rest) = subject.split_at(at + 2);
    let head = &prefix[..prefix.len() - 2];
    let head = head.strip_suffix('!').unwrap_or(head);
    let kind = head.split('(').next().unwrap_or_default();
    let scope = &head[kind.len()..];
    let typed = !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase())
        && (scope.is_empty()
            || (scope.starts_with('(')
                && scope.ends_with(')')
                && scope.find(')') == Some(scope.len() - 1)));
    let word: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
    let capitalized = word.starts_with(|c: char| c.is_ascii_uppercase())
        && word.chars().skip(1).all(|c| c.is_ascii_lowercase())
        && !rest[word.len()..].starts_with(|c: char| c.is_ascii_digit());
    if typed && capitalized {
        format!("{prefix}{}{}", word.to_lowercase(), &rest[word.len()..])
    } else {
        subject
    }
}

fn generated_commit(reply: &Value, conventional: bool) -> Option<Suggestion> {
    let subject = scm_prompt::commit_subject(reply["subject"].as_str()?);
    let body = reply["body"].as_str()?.trim().to_string();
    let trimmed = subject.trim_end_matches('.').trim().to_string();
    let subject = if conventional {
        lowercase_description(trimmed)
    } else {
        trimmed
    };
    let subject = match scm_prompt::grapheme_prefix(&subject, 72).trim_end() {
        "" => "Update project files".to_string(),
        kept => kept.to_string(),
    };
    Some(Suggestion {
        subject,
        body,
        branch: reply["branch"].as_str().map(feature_branch_name),
    })
}

fn progress_text(value: &str) -> Option<String> {
    let mut plain = String::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
            continue;
        }
        // Hooks often colour their output; the progress line shows plain text.
        if chars.next_if_eq(&'[').is_some() {
            while chars.next_if(|c| !('@'..='~').contains(c)).is_some() {}
        }
        chars.next();
    }
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        scm_prompt::grapheme_prefix(trimmed, PROGRESS_TEXT)
            .trim_end()
            .to_string(),
    )
}

/// Tells a commit's hooks to the client.
struct Hooks<'a, 'b> {
    action: &'a Action<'b>,
    current: Mutex<Option<String>>,
}

impl CommitProgress for Hooks<'_, '_> {
    fn output(&self, stream: &str, text: &str) {
        let Some(text) = progress_text(text) else {
            return;
        };
        let hook = self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.action.event(
            json!({"kind": "hook_output", "hookName": hook, "stream": stream, "text": text}),
        );
    }

    fn hook_started(&self, name: &str) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(name.to_string());
        self.action
            .event(json!({"kind": "hook_started", "hookName": name}));
    }

    fn hook_finished(&self, name: &str, exit_code: Option<i64>, duration_ms: u64, _: bool) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if current.as_deref() == Some(name) {
            *current = None;
        }
        drop(current);
        self.action.event(json!({
            "kind": "hook_finished",
            "hookName": name,
            "exitCode": exit_code,
            "durationMs": duration_ms,
        }));
    }
}

fn truncated(value: &str) -> String {
    if value.encode_utf16().count() <= TOAST_DESCRIPTION {
        return value.to_string();
    }
    format!(
        "{}...",
        scm_prompt::grapheme_prefix(value, TOAST_DESCRIPTION - 3).trim_end()
    )
}

impl Action<'_> {
    fn perform(
        &self,
        phase: &Mutex<Option<&'static str>>,
        created: &Mutex<Option<String>>,
    ) -> Result<Value, Stopped> {
        let cwd = self.input.cwd.as_str();
        let at = |name: &'static str| {
            *phase.lock().unwrap_or_else(PoisonError::into_inner) = Some(name);
        };
        let lock = checkout_lock(cwd);
        let held = lock.lock().unwrap_or_else(PoisonError::into_inner);

        let initial = ocean_git::status_details_remote(cwd, true)?;
        let needs_push = |branch: Option<&str>, upstream: bool, ahead: u64| {
            let Some(branch) = branch else { return false };
            if !upstream || ahead > 0 {
                return true;
            }
            // A current upstream says nothing about a separate push remote.
            push_target(cwd, branch, true)
                .unwrap_or(None)
                .is_some_and(|target| target.2)
        };
        let has_upstream = initial.upstream_ref.is_some();
        let wants_push = matches!(
            self.input.action.as_str(),
            "push" | "commit_push" | "commit_push_pr"
        ) || (self.input.action == "create_pr"
            && (!has_upstream
                || needs_push(initial.branch.as_deref(), has_upstream, initial.ahead_count)));
        let wants_pr = self.input.wants_pull_request();
        if self.input.feature_branch && !self.input.commits() {
            return Err(Stopped::manager(
                "runStackedAction",
                cwd,
                None,
                "Feature-branch checkout is only supported for commit actions.",
            ));
        }
        let mut phases = Vec::new();
        if self.input.feature_branch {
            phases.push("branch");
        }
        if self.input.commits() {
            phases.push("commit");
        }
        if wants_push {
            phases.push("push");
        }
        if wants_pr {
            phases.push("pr");
        }
        self.event(json!({"kind": "action_started", "phases": phases}));

        let detached = |what: &str| {
            Stopped::manager(
                "runStackedAction",
                cwd,
                None,
                format!("Cannot {what} from detached HEAD."),
            )
        };
        if !self.input.feature_branch && initial.branch.is_none() {
            if wants_push {
                return Err(detached("push"));
            }
            if wants_pr {
                return Err(detached("create a pull request"));
            }
        }
        if let Some(expected) = &self.input.expected_branch
            && initial.branch.as_deref() != Some(expected)
        {
            return Err(Stopped::manager(
                "runStackedAction",
                cwd,
                None,
                format!("{expected} is no longer checked out at {cwd}. Nothing was changed."),
            ));
        }
        let writer = self.writer();
        // A feature branch moves the checkout on purpose.
        let step_branch = self
            .input
            .expected_branch
            .as_deref()
            .filter(|_| !self.input.feature_branch);

        let mut branch_step = json!({"status": "skipped_not_requested"});
        let mut suggestion = None;
        let mut current = initial.branch.clone();
        if self.input.feature_branch {
            at("branch");
            self.phase("branch", "Preparing feature branch...");
            let (name, found) = self.feature_branch(&writer, initial.branch.as_deref(), created)?;
            branch_step = json!({"status": "created", "name": name});
            current = Some(name);
            suggestion = Some(found);
        }
        // A stale origin/HEAD hides the default branch from status, so check
        // before anything is committed or pushed to it.
        if wants_pr
            && !self.input.feature_branch
            && let Some(branch) = initial.branch.as_deref()
        {
            pull_request_open::refuse_base_head(self.state, cwd, branch, has_upstream)?;
        }
        self.cancelled()?;

        let mut commit_step = json!({"status": "skipped_not_requested"});
        let mut index_sync_failed = false;
        if self.input.commits() {
            at("commit");
            let made = self.commit_step(&writer, current.as_deref(), suggestion, step_branch)?;
            match made {
                Some((sha, subject, sync_failed)) => {
                    index_sync_failed = sync_failed;
                    commit_step =
                        json!({"status": "created", "commitSha": sha, "subject": subject});
                }
                None => commit_step = json!({"status": "skipped_no_changes"}),
            }
        }
        drop(held);
        self.cancelled()?;

        let mut push_step = json!({"status": "skipped_not_requested"});
        let mut pushed = None;
        if wants_push {
            self.phase("push", "Pushing...");
            at("push");
            // The request is opened for the pushed branch, so push it by name.
            let expected = step_branch.or(current.as_deref().filter(|_| wants_pr));
            let done = push_current_branch(cwd, current.as_deref(), expected, true, self.cancel)?;
            if done.pushed {
                pull_request_open::share_branch_base(self.state, cwd, &done.branch);
            }
            push_step = push_value(&done);
            pushed = Some(done);
        }
        self.cancelled()?;

        let mut pr_step = json!({"status": "skipped_not_requested"});
        if wants_pr {
            let label = pull_request_open::terms(self.state, cwd).short;
            self.phase("pr", &format!("Preparing {label}..."));
            at("pr");
            pr_step = pull_request_open::open(&pull_request_open::Open {
                state: self.state,
                cwd,
                fallback_branch: current.as_deref(),
                expected_branch: current.as_deref(),
                pushed: pushed.as_ref(),
                content: pull_request_open::Content::Written {
                    writer: &writer,
                    ask: &|operation, source, prompt, schema| {
                        self.ask(operation, source, &writer, prompt, schema)
                    },
                },
                phase: &|label| self.phase("pr", label),
            })?;
        }

        let steps = Steps {
            branch: branch_step,
            commit: commit_step,
            push: push_step,
            pr: pr_step,
            index_sync_failed,
        };
        Ok(self.result(steps))
    }

    fn writer(&self) -> Writer {
        let settings = self.state.settings.snapshot().settings;
        let project = self.project_id();
        let own = project
            .as_deref()
            .map(|project| settings["projectSettingsOverrides"][project].clone())
            .unwrap_or_default();
        let value = |key: &str| {
            own.get(key)
                .cloned()
                .unwrap_or_else(|| settings[key].clone())
        };
        let usual = match value("textGenerationModelSelection") {
            Value::Null => json!({
                "instanceId": "codex",
                "model": "gpt-6-luna",
                "options": [{"id": "reasoningEffort", "value": "low"}],
            }),
            chosen => chosen,
        };
        let state_dir = self.state.settings.state_dir().unwrap_or_default();
        // The writer's own model only while its provider is switched on.
        let selection = Some(value("sourceControlWriterModelSelection"))
            .filter(|chosen| {
                chosen["instanceId"].as_str().is_some_and(|id| {
                    crate::chat::text_provider(&state_dir, &settings, id).is_some()
                })
            })
            .unwrap_or(usual);
        Writer {
            selection,
            style: value("sourceControlWritingStyle"),
        }
    }

    /// The thread's project, else the named one, else the one at this folder.
    fn project_id(&self) -> Option<String> {
        let database = self.state.db_path.as_deref()?;
        let store = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        let one = |sql: &str, value: &str| {
            store
                .query_row(sql, [value], |row| row.get::<_, String>(0))
                .ok()
        };
        self.input
            .thread_id
            .as_deref()
            .and_then(|thread| {
                one(
                    "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    thread,
                )
            })
            .or_else(|| self.input.project_id.clone())
            .or_else(|| {
                one(
                    "SELECT project_id FROM projection_projects WHERE workspace_root = ?1 AND deleted_at IS NULL",
                    &self.input.cwd,
                )
            })
    }

    /// The message the person typed, or one the model writes from the staged changes.
    fn suggestion(
        &self,
        writer: &Writer,
        branch: Option<&str>,
        include_branch: bool,
    ) -> Result<Option<Suggestion>, Stopped> {
        let cwd = self.input.cwd.as_str();
        let typed = self
            .input
            .commit_message
            .as_deref()
            .and_then(custom_message);
        let Some(context) =
            prepare_commit_context(cwd, self.input.file_paths.as_deref(), typed.is_none())?
        else {
            return Ok(None);
        };
        if let Some((subject, body)) = typed {
            let branch = include_branch.then(|| feature_branch_name(&subject));
            return Ok(Some(Suggestion {
                subject,
                body,
                branch,
            }));
        }
        let policy = pull_request_open::style_policy(cwd, writer);
        let summary = limit_context(&context.staged_summary, 8_000);
        let patch = limit_context(&context.staged_patch, 50_000);
        let prompt = scm_prompt::commit_prompt(&CommitPrompt {
            branch,
            staged_summary: &summary,
            staged_patch: &patch,
            include_branch,
            instructions: policy.commit.as_deref(),
        });
        let schema = if include_branch {
            scm_prompt::COMMIT_BRANCH_SCHEMA
        } else {
            scm_prompt::COMMIT_SCHEMA
        };
        let reply = self.ask(
            "generateCommitMessage",
            "commit_message",
            writer,
            &prompt,
            schema,
        )?;
        generated_commit(&reply, policy.conventional)
            .map(Some)
            .ok_or_else(|| {
                Stopped::text(
                    "generateCommitMessage",
                    "The model returned invalid structured output.",
                )
            })
    }

    /// Creates and checks out a branch named after the change.
    fn feature_branch(
        &self,
        writer: &Writer,
        branch: Option<&str>,
        created: &Mutex<Option<String>>,
    ) -> Result<(String, Suggestion), Stopped> {
        let cwd = self.input.cwd.as_str();
        // A detached checkout is identified by its commit; an unborn one has neither.
        let start = |branch: Option<&str>| {
            let args = ["rev-parse", "--verify", "HEAD^{commit}"];
            let head = Call::new("GitVcsDriver.resolveCommit", cwd, &args)
                .stdout()
                .ok()
                .map(|head| head.trim().to_string())?;
            Some(branch.map_or(head, |branch| format!("refs/heads/{branch}")))
        };
        let from = start(branch);
        let refused = |detail: String| Stopped::manager("runFeatureBranchStep", cwd, None, detail);
        let Some(mut suggestion) = self.suggestion(writer, branch, true)? else {
            return Err(refused(
                "Cannot create a feature branch because there are no changes to commit.".into(),
            ));
        };
        let preferred = suggestion
            .branch
            .clone()
            .unwrap_or_else(|| feature_branch_name(&suggestion.subject));
        let mut existing = ocean_git::launch::local_branch_names(cwd)?;
        if from.is_none()
            && let Some(branch) = branch
        {
            existing.push(branch.to_string());
        }
        let name = free_branch_name(&existing, &preferred);
        let guard = "GitWorkflowService.runStackedAction";
        if let Err(refusal) = git::busy_checkout(self.state, guard, cwd) {
            let detail = refusal["detail"].as_str().unwrap_or_default();
            return Err(Stopped {
                message: format!("Git command failed in {guard} ({cwd}): {detail}"),
                error: refusal,
            });
        }
        // Another checkout can switch HEAD while the name is generated.
        let now = refs::current_branch(cwd)?;
        if now.as_deref() != branch || start(now.as_deref()) != from {
            return Err(refused(format!(
                "{} is no longer checked out at {cwd}. Nothing was changed.",
                branch.unwrap_or("The starting commit")
            )));
        }
        let record = || {
            *created.lock().unwrap_or_else(PoisonError::into_inner) = Some(name.clone());
        };
        let switched = if from.is_none() {
            let args = ["checkout", "-b", name.as_str(), "--"];
            let mut call = Call::new(
                "GitVcsDriver.runFeatureBranchStep.unbornCheckout",
                cwd,
                &args,
            );
            call.timeout = None;
            call.run().map(|_| ())
        } else {
            let start = from.as_deref().unwrap_or("HEAD");
            let args = ["branch", "--", name.as_str(), start];
            let mut call = Call::new("GitVcsDriver.createRef", cwd, &args);
            call.english = true;
            call.run()
                .and_then(|_| refs::switch_ref(cwd, &name).map(|_| ()))
        };
        if let Err(failure) = switched {
            // A failing post-checkout hook can leave HEAD on the new branch.
            if refs::current_branch(cwd).ok().flatten().as_deref() == Some(name.as_str()) {
                record();
            }
            return Err(failure.into());
        }
        record();
        suggestion.branch = Some(name.clone());
        Ok((name, suggestion))
    }

    /// The commit's id, subject and whether the index could not be brought up.
    fn commit_step(
        &self,
        writer: &Writer,
        branch: Option<&str>,
        prepared: Option<Suggestion>,
        expected: Option<&str>,
    ) -> Result<Option<(String, String, bool)>, Stopped> {
        let cwd = self.input.cwd.as_str();
        let typed = self
            .input
            .commit_message
            .as_deref()
            .and_then(custom_message);
        let from_branch_step = prepared.is_some();
        let suggestion = match prepared {
            Some(found) => Some(found),
            None => match typed.clone() {
                Some((subject, body)) => Some(Suggestion {
                    subject,
                    body,
                    branch: None,
                }),
                None => {
                    self.phase("commit", "Generating commit message...");
                    self.suggestion(writer, branch, false)?
                }
            },
        };
        let Some(suggestion) = suggestion else {
            return Ok(None);
        };
        let mut started =
            json!({"kind": "phase_started", "phase": "commit", "label": "Committing..."});
        if from_branch_step && let Some(branch) = branch {
            started["createdBranch"] = json!(branch);
        }
        self.event(started);
        self.cancelled()?;
        let hooks = Hooks {
            action: self,
            current: Mutex::new(None),
        };
        let made = commit(
            &CommitInput {
                cwd,
                subject: &suggestion.subject,
                body: &suggestion.body,
                expected_branch: expected,
                files: self.input.file_paths.as_deref(),
                unverified: !from_branch_step && typed.is_some(),
                cancel: self.cancel,
            },
            &hooks,
        )?;
        let Some(made) = made else {
            return Ok(None);
        };
        let running = hooks
            .current
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(name) = running {
            self.event(json!({
                "kind": "hook_finished",
                "hookName": name,
                "exitCode": 0,
                "durationMs": null,
            }));
        }
        Ok(Some((made.sha, suggestion.subject, made.index_sync_failed)))
    }

    /// The finished action with what to say and offer next.
    fn result(&self, steps: Steps) -> Value {
        let cwd = self.input.cwd.as_str();
        let action = self.input.action.as_str();
        let terms = pull_request_open::terms(self.state, cwd);
        let text = |value: &Value| value.as_str().map(str::to_string);
        let short_sha = text(&steps.commit["commitSha"])
            .map(|sha| sha.chars().take(SHORT_SHA).collect::<String>());
        let pr_status = steps.pr["status"].as_str().unwrap_or_default();
        let opened = matches!(pr_status, "created" | "opened_existing");
        let (title, description) = if opened {
            let number = steps.pr["number"]
                .as_u64()
                .map(|number| format!(" #{number}"))
                .unwrap_or_default();
            let verb = if pr_status == "created" {
                "Created"
            } else {
                "Opened"
            };
            (
                format!("{verb} {}{number}", terms.short),
                text(&steps.pr["title"]),
            )
        } else if steps.push["status"] == "pushed" {
            let target =
                text(&steps.push["upstreamBranch"]).or_else(|| text(&steps.push["branch"]));
            let sha = short_sha.map(|sha| format!(" {sha}")).unwrap_or_default();
            let branch = target.map(|name| format!(" to {name}")).unwrap_or_default();
            (
                format!("Pushed{sha}{branch}"),
                text(&steps.commit["subject"]),
            )
        } else if steps.commit["status"] == "created" {
            let title = short_sha.map_or_else(
                || "Committed changes".to_string(),
                |sha| format!("Committed {sha}"),
            );
            (title, text(&steps.commit["subject"]))
        } else {
            ("Done".to_string(), None)
        };

        let last = (action != "commit")
            .then(|| ocean_git::status_details_remote(cwd, false).ok())
            .flatten()
            .filter(|status| status.branch.is_some());
        let on_default = last.as_ref().is_some_and(|status| status.is_default_branch);
        let explicit = opened
            .then(|| text(&steps.pr["url"]))
            .flatten()
            .filter(|url| !url.is_empty());
        let just_pushed =
            matches!(action, "commit_push" | "push") && steps.push["status"] == "pushed";
        let found = last
            .as_ref()
            .filter(|status| {
                just_pushed
                    && steps.branch["status"] != "created"
                    && !on_default
                    && explicit.is_none()
                    && status.upstream_ref.is_some()
            })
            .and_then(|status| {
                pull_request_open::open_url(
                    self.state,
                    cwd,
                    status.branch.as_deref()?,
                    status.upstream_ref.as_deref(),
                )
            });
        let url = found.or(explicit);
        let cta = if action == "commit" && steps.commit["status"] == "created" {
            json!({"kind": "run_action", "label": "Push", "action": {"kind": "push"}})
        } else if let Some(url) = url.filter(|_| {
            matches!(
                action,
                "push" | "create_pr" | "commit_push" | "commit_push_pr"
            ) && (!on_default || opened)
        }) {
            json!({"kind": "open_pr", "label": format!("View {}", terms.short), "url": url})
        } else if just_pushed && last.is_some() && !on_default {
            json!({
                "kind": "run_action",
                "label": format!("Create {}", terms.short),
                "action": {"kind": "create_pr"},
            })
        } else {
            json!({"kind": "none"})
        };
        let mut toast = json!({"title": title, "cta": cta});
        if let Some(description) = description.filter(|text| !text.is_empty()) {
            toast["description"] = json!(truncated(&description));
        }
        if steps.index_sync_failed {
            toast["description"] = json!(
                "Git could not update its index after the commit. Check git status before your next commit."
            );
        }
        json!({
            "action": action,
            "branch": steps.branch,
            "commit": steps.commit,
            "push": steps.push,
            "pr": steps.pr,
            "toast": toast,
        })
    }
}

fn push_value(pushed: &Pushed) -> Value {
    let mut value = json!({
        "status": if pushed.pushed { "pushed" } else { "skipped_up_to_date" },
        "branch": pushed.branch,
    });
    if let Some(upstream) = &pushed.upstream_branch {
        value["upstreamBranch"] = json!(upstream);
    }
    if let Some(set) = pushed.set_upstream {
        value["setUpstream"] = json!(set);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_branch_name_is_numbered() {
        let existing = ["feature/add-thing".to_string(), "fix/a/b".to_string()];
        assert_eq!(
            free_branch_name(&existing, "Add thing"),
            "feature/add-thing-2"
        );
        assert_eq!(free_branch_name(&existing, "fix/a"), "fix/a-2");
    }
}
