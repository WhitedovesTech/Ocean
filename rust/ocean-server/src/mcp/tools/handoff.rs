//! `ocean_worktree_handoff`: Node's `WorktreeMcpService.handoff`.

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};
use tokio::runtime::Handle;

use ocean_git::{hooks, launch as git, refs};

use super::{
    Call, client_input,
    context::{self, store, text},
    settings_of::Settings,
    threads::COMPONENT,
};
use crate::{
    agent_access,
    launch_worktree::git_message,
    mcp::reply::{Failure, Outcome},
    setup_script,
    task_folders::{self, ProjectCommandsPermission},
    worktree_rpc::Chosen,
};

pub(super) const NAME: &str = "ocean_worktree_handoff";

/// Two handoffs of one thread would make two worktrees and orphan one.
static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Claimed(String);

impl Claimed {
    fn new(thread_id: &str) -> Option<Self> {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(thread_id.to_string())
            .then(|| Self(thread_id.to_string()))
    }
}

impl Drop for Claimed {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

fn refused(code: &str, message: impl AsRef<str>) -> Failure {
    super::worktree::refused(code, message)
}

fn failed(prefix: &str, detail: impl std::fmt::Display) -> Failure {
    refused("operation_failed", format!("{prefix}: {detail}"))
}

fn invalid(message: impl AsRef<str>) -> Failure {
    refused("invalid_request", message)
}

/// The worktree this call made.
struct Made {
    path: String,
    branch: String,
    task_folder: Option<String>,
}

pub(super) async fn handoff(call: &Call<'_>, arguments: &Value) -> Outcome {
    context::guard_threads(call, &[])?;
    let state = Arc::clone(call.state);
    let mcp = Arc::clone(call.mcp);
    let caller = call.caller.clone();
    let headers = call.headers.clone();
    let arguments = arguments.clone();
    let runtime = Handle::current();
    // Git runs and the writer is waited for, so this leaves the request's task,
    // and goes on to the end if the request is dropped.
    tokio::task::spawn_blocking(move || {
        let call = Call {
            state: &state,
            mcp: &mcp,
            caller: &caller,
            headers: &headers,
            client: &client_input::Client::Unable,
        };
        let _claimed = Claimed::new(&caller.thread_id).ok_or_else(|| {
            refused(
                "handoff_in_progress",
                format!(
                    "A worktree handoff is already in progress for thread '{}'.",
                    caller.thread_id
                ),
            )
        })?;
        run(&call, &arguments, &runtime)
    })
    .await
    .map_err(|_| refused("operation_failed", "The worktree handoff stopped."))?
}

fn thread_of(call: &Call<'_>) -> Result<Value, Failure> {
    let thread_id = &call.caller.thread_id;
    context::shell(call, thread_id)?
        .filter(|thread| thread["deletedAt"].is_null())
        .ok_or_else(|| {
            refused(
                "thread_not_found",
                format!("Thread '{thread_id}' was not found."),
            )
        })
}

fn already_in_worktree(thread_id: &str, path: &str) -> Failure {
    refused(
        "already_in_worktree",
        format!("Thread '{thread_id}' is already attached to worktree '{path}'."),
    )
}

fn run(call: &Call<'_>, arguments: &Value, runtime: &Handle) -> Outcome {
    let state = call.state;
    let thread_id = call.caller.thread_id.as_str();
    let wanted = context::argument(arguments, "branch").unwrap_or_default();
    let thread = thread_of(call)?;
    if let Some(path) = thread["worktreePath"].as_str() {
        return Err(already_in_worktree(thread_id, path));
    }
    if !thread["archivedAt"].is_null() {
        return Err(invalid(format!(
            "Thread '{thread_id}' is archived and cannot be handed off to a worktree."
        )));
    }
    let resume_run = thread["activeRunId"].as_str().map(str::to_string);
    let project_id = text(&thread, "projectId");
    let project = store(call)?
        .read_projects()
        .map_err(|error| failed(&format!("Unable to read project {project_id}"), error))?
        .into_iter()
        .find(|project| project["id"] == project_id)
        .ok_or_else(|| {
            refused(
                "project_not_found",
                format!("Project '{project_id}' was not found for thread '{thread_id}'."),
            )
        })?;
    let root = text(&project, "workspaceRoot");

    // The agent asks, so its thread's modes decide what of the project's own
    // code runs for it: as they are when each piece is about to run.
    let full = || thread_of(call).is_ok_and(|thread| agent_access::full_access(state, &thread));
    let permission = || {
        if full() {
            ProjectCommandsPermission::Permitted
        } else {
            ProjectCommandsPermission::AgentBelowFullAccess
        }
    };

    let plan = task_folders::plan(
        project_id,
        text(&project, "title"),
        Path::new(root),
        project["trackedFolders"]
            .as_array()
            .map_or(&[][..], Vec::as_slice),
        None,
        true,
        false,
    )
    .map_err(|detail| failed("Unable to read the project's repositories", detail))?;
    task_folders::require_some_repository(plan.as_ref()).map_err(invalid)?;
    let is_repository = plan.as_ref().is_none_or(|plan| plan.project_is_repository);
    // The repository's hooks are its own code: below Full access, Git starts
    // none of them.
    let mut folders = vec![root.to_string()];
    if let Some(plan) = &plan {
        folders.extend(
            plan.tracked_repositories
                .iter()
                .map(|repo| repo.to_string_lossy().into_owned()),
        );
        if !plan.project_is_repository {
            folders.remove(0);
        }
    }

    let current = refs::current_branch(root)
        .map_err(|error| failed("Unable to read git status", git_message(&error)))?;
    if is_repository && refs::is_repository(root) == Some(false) {
        return Err(invalid(format!(
            "Project workspace '{root}' is not a git repository."
        )));
    }
    if is_repository
        && git::local_branch_names(root)
            .map_err(|error| failed("Unable to list branches", git_message(&error)))?
            .iter()
            .any(|name| name == wanted)
    {
        let checkout = refs::list_refs(
            root,
            &refs::ListRefsInput {
                query: Some(wanted.to_string()),
                cursor: None,
                include_matching_remote_refs: false,
                ref_kind: Some(refs::RefKind::Local),
                limit: None,
            },
        )
        .ok()
        .and_then(|listed| {
            listed
                .refs
                .into_iter()
                .find(|found| found.name == wanted && found.is_remote != Some(true))
        })
        .and_then(|found| found.worktree_path);
        let (at, and) = checkout.map_or((String::new(), ""), |path| {
            (
                format!(" and is checked out at '{path}'"),
                " and its worktree",
            )
        });
        return Err(invalid(format!(
            "Branch '{wanted}' already exists{at}. Choose a different branch name, or delete the existing branch{and} first."
        )));
    }

    let asked_base = context::argument(arguments, "baseRef");
    let base = match asked_base {
        Some(base) => base.to_string(),
        // Each repository starts from its own default branch.
        None if !is_repository => "HEAD".to_string(),
        None => current.ok_or_else(|| {
            invalid(
                "Could not determine the current branch of the project workspace (detached HEAD?). Pass baseRef explicitly.",
            )
        })?,
    };
    let start_from_origin = arguments["startFromOrigin"].as_bool().unwrap_or_else(|| {
        Settings::new(&state.settings.snapshot().settings)
            .for_project(project_id, "newWorktreesStartFromOrigin")
            == true
    });

    let mut start = base.clone();
    let mut base_name = base.clone();
    let mut started_from_origin = false;
    if start_from_origin && is_repository {
        let fetched = hooked(full(), &folders, || {
            git::remote_base(root, &base)?
                .map(|remote| git::fetch_base(root, &remote))
                .transpose()
        })
        .and_then(|fetched| fetched)
        .map_err(|error| {
            failed(
                &format!("Unable to fetch the remote base of '{base}'"),
                git_message(&error),
            )
        })?;
        if let Some((commit, name)) = fetched.flatten() {
            start = commit;
            base_name = format!("refs/remotes/{name}");
            started_from_origin = true;
        }
    }

    let cannot_create = |detail: String| failed("Unable to create the worktree", detail);
    let mut left_out = None;
    let made = if let Some(plan) = &plan {
        let created = hooked(full(), &folders, || {
            task_folders::create(
                state,
                plan,
                wanted,
                (&start, &base_name),
                asked_base,
                start_from_origin,
                &permission,
                true,
                |_, _| {},
            )
        })
        .map_err(|error| cannot_create(git_message(&error)))?
        .map_err(cannot_create)?;
        // A layout command is handed the branch name, not the fetched commit.
        started_from_origin =
            !created.laid_out && (started_from_origin || created.repositories_from_origin);
        if !created.skipped_details.is_empty() {
            let joined = created
                .skipped_details
                .iter()
                .map(|detail| detail.trim_end_matches('.'))
                .collect::<Vec<_>>()
                .join("; ");
            let pronoun = if created.skipped_details.len() == 1 {
                "it"
            } else {
                "them"
            };
            left_out = Some(format!("{joined}. Continued without {pronoun}."));
        }
        Made {
            path: created.task_folder.project_path,
            branch: created.branch,
            task_folder: Some(created.task_folder.root),
        }
    } else {
        let created = hooked(full(), &folders, || {
            Chosen::read(state, Some(project_id)).create(
                root,
                &start,
                Some(wanted),
                Some(&base_name),
                None,
                None,
            )
        })
        .and_then(|created| created)
        .map_err(|error| cannot_create(git_message(&error)))?;
        Made {
            path: created.path,
            branch: created.ref_name,
            task_folder: None,
        }
    };

    let id = uuid::Uuid::new_v4().to_string();
    let id_of = |kind: &str, operation: &str| {
        format!(
            "{kind}:mcp:{}:{operation}:{id}",
            utf8_percent_encode(&call.caller.credential_id, COMPONENT)
        )
    };
    let message_id = id_of("message", "worktree-continuation");
    let bind = || -> Result<crate::writer::CommitOutcome, Failure> {
        // A binding made meanwhile keeps its worktree; this one goes.
        let recheck = thread_of(call)?;
        if let Some(path) = recheck["worktreePath"].as_str() {
            return Err(already_in_worktree(thread_id, path));
        }
        if !recheck["archivedAt"].is_null() {
            return Err(invalid(format!(
                "Thread '{thread_id}' was archived while the worktree was being created; the handoff was rolled back."
            )));
        }
        let mut command = json!({
            "type": "thread.metadata.update",
            "commandId": id_of("command", "worktree-handoff"),
            "threadId": thread_id,
            "branch": made.branch,
            "worktreePath": made.path,
            "expectedWorktreePath": null,
        });
        // Binding ends the caller's turn; a later send could lose the race.
        if let Some(prompt) = context::argument(arguments, "continuationPrompt") {
            command["continuation"] = json!({ "messageId": message_id, "text": prompt });
        } else if let Some(run) = &resume_run {
            command["continuation"] = json!({ "messageId": message_id, "resumeRunId": run });
        }
        context::chat(call)?
            .engine
            .dispatch(command)
            .map_err(|error| failed("Unable to re-point the thread at the worktree", error))
    };
    let bound = match bind() {
        Ok(bound) => bound,
        Err(failure) => {
            remove(call, root, &folders, &made, &full, &permission);
            return Err(failure);
        }
    };
    let continuation = bound
        .stored_events
        .iter()
        .find(|stored| {
            stored.event.event_type == "run.created"
                && stored.event.payload["userMessageId"] == message_id.as_str()
        })
        .map_or_else(
            || json!({ "status": "skipped" }),
            |stored| {
                let delivery = if stored.event.payload["status"] == "queued" {
                    "queued"
                } else {
                    "started"
                };
                json!({ "status": "scheduled", "delivery": delivery })
            },
        );
    crate::git::refresh_status_detached(state, &made.path);

    let mut setup = json!({ "status": "skipped" });
    let asked = arguments["runSetupScript"] != false;
    let below_full = asked && !full();
    if asked && !below_full {
        setup = run_setup(call, runtime, &project, &made.path, &full);
    }

    let scheduled = continuation["status"] == "scheduled";
    let mut note = String::from(if scheduled {
        "Handoff recorded. Changing the workspace ends this provider turn. The follow-up runs in the worktree and picks up the conversation. The worktree stays after the thread is deleted."
    } else {
        "Handoff recorded. The next message runs in the worktree. The worktree stays after the thread is deleted."
    });
    if below_full {
        note.push_str(
            " Project setup scripts do not run for a handoff from a thread below Full access.",
        );
    }
    if let Some(detail) = left_out {
        note.push(' ');
        note.push_str(&detail);
    }
    Ok(json!({
        "worktreePath": made.path,
        "branch": made.branch,
        "baseRef": base,
        "startedFromOrigin": started_from_origin,
        "setupScript": setup,
        "continuation": continuation,
        "note": note,
    }))
}

/// Runs `run` with the repositories' hooks on only when `allowed`.
fn hooked<T>(
    allowed: bool,
    folders: &[String],
    run: impl FnOnce() -> T,
) -> Result<T, refs::Failed> {
    if allowed {
        return Ok(run());
    }
    hooks::without_hooks_in(folders, run)
}

fn run_setup(
    call: &Call<'_>,
    runtime: &Handle,
    project: &Value,
    worktree: &str,
    allowed: &dyn Fn() -> bool,
) -> Value {
    let state = call.state;
    let settings = state.settings.snapshot().settings;
    let Some(script) = setup_script::setup_of(&settings, text(project, "id"), &project["scripts"])
    else {
        return json!({ "status": "no-script" });
    };
    let name = text(&script, "name");
    let terminals = state.terminals.get(state.settings.state_dir());
    let started = setup_script::start(
        &terminals,
        runtime,
        &setup_script::Script {
            thread_id: &call.caller.thread_id,
            id: text(&script, "id"),
            command: text(&script, "command"),
            project_root: text(project, "workspaceRoot"),
            worktree,
            settle_terminal: None,
            observed: false,
            may_type: allowed,
        },
    );
    match started {
        // Nothing waits for it: the terminal shows how it went.
        Ok(_) => json!({
            "status": "started",
            "scriptName": name,
            "terminalId": format!("setup-{}", text(&script, "id")),
        }),
        Err(detail) => json!({ "status": "failed", "detail": detail }),
    }
}

/// Undoes a worktree the thread never came to use.
fn remove(
    call: &Call<'_>,
    root: &str,
    folders: &[String],
    made: &Made,
    full: &dyn Fn() -> bool,
    permission: &dyn Fn() -> ProjectCommandsPermission,
) {
    let removed = hooked(full(), folders, || match &made.task_folder {
        Some(folder) => task_folders::remove_created(call.state, folder, &made.branch, permission),
        None => {
            if let Err(error) = ocean_git::worktrees::remove_worktree(root, &made.path, true, false)
            {
                eprintln!("failed to remove a handoff's worktree: {}", error.detail);
            } else if let Err(error) = ocean_git::worktrees::delete_branch(root, &made.branch) {
                eprintln!("failed to delete a handoff's branch: {}", error.detail);
            }
        }
    });
    if let Err(error) = removed {
        eprintln!("failed to remove a handoff's worktree: {}", error.detail);
    }
}
