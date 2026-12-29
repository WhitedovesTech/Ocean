//! `ocean_thread_launch`: a top-level thread, launched as
//! `orchestration.launchThread` launches one, within what the caller may do.

use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    Call,
    calls::outcome,
    context::{assert_live, caller, chat, dispatch, shell, store, text},
    models, projects,
    pull_requests::from_url,
    queue::first_line,
    settings_of::Settings,
    threads::thread_link,
};
use crate::{
    attachment_claims,
    launch_worktree::{self, Project},
    mcp::reply::{Failure, Outcome},
    path_safety,
};

pub(super) const NAME: &str = "ocean_thread_launch";

fn operation() -> Failure {
    Failure::failed("The operation could not be completed.")
}

fn rank(mode: &str) -> u8 {
    match mode {
        "approval-required" => 0,
        "auto-accept-edits" => 1,
        "auto" => 2,
        _ => 3,
    }
}

/// The mode asked for, never broader than the caller's. An inherited mode the
/// provider does not offer steps down; a requested one is refused instead.
pub(super) fn runtime_mode(
    parent: &str,
    requested: Option<&str>,
    target: Option<(&str, &Value)>,
) -> Result<String, Failure> {
    let inherited = requested.is_none_or(|mode| mode == "inherit");
    let resolved = if inherited {
        parent
    } else {
        requested.unwrap_or(parent)
    };
    if rank(resolved) > rank(parent) {
        return Err(Failure::orchestrator(
            "runtime_mode_escalation_denied",
            format!("Child runtime mode {resolved} is broader than parent mode {parent}."),
        ));
    }
    let Some((instance, supported)) = target else {
        return Ok(resolved.to_string());
    };
    let supported: Vec<&str> = supported
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if supported.is_empty() || supported.contains(&resolved) {
        return Ok(resolved.to_string());
    }
    if !inherited {
        return Err(Failure::invalid(format!(
            "Provider {instance} does not offer runtime mode {resolved}, so it would run as approval-required. Use one of: {}.",
            supported.join(", ")
        )));
    }
    Ok(supported
        .into_iter()
        .filter(|mode| rank(mode) <= rank(resolved))
        .max_by_key(|mode| rank(mode))
        .unwrap_or("approval-required")
        .to_string())
}

pub(super) fn interaction_mode(parent: &str, requested: Option<&str>) -> Result<String, Failure> {
    let resolved = requested
        .filter(|mode| *mode != "inherit")
        .unwrap_or(parent);
    if resolved != "plan" && parent == "plan" {
        return Err(Failure::orchestrator(
            "interaction_mode_escalation_denied",
            format!("Child interaction mode {resolved} is broader than parent mode {parent}."),
        ));
    }
    Ok(resolved.to_string())
}

/// A fixed-length id, so a long key fits the folder names derived from it.
fn keyed_command_id(namespace: &str, key: &str) -> String {
    let pair = json!([namespace, key]).to_string();
    let digest = Sha256::digest(pair.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("mcp:launch:{hex}")
}

fn git(root: &str, args: &[&str]) -> Option<(i32, String, String)> {
    ocean_git::run_driver_command(Path::new(root), args, Duration::from_secs(5))
        .ok()
        .map(|output| (output.code, output.stdout_lossy(), output.stderr_lossy()))
}

/// The path Git registered for a worktree of the project, so a launch cannot
/// be bound to any folder of this computer.
fn project_worktree(root: &str, asked: &str) -> Result<String, Failure> {
    let real = |path: &str| path_safety::canonicalize_strip_verbatim(Path::new(path)).ok();
    let listed = git(root, &["worktree", "list", "--porcelain", "-z"])
        .filter(|(code, _, _)| *code == 0)
        .map(|(_, stdout, _)| stdout)
        .unwrap_or_default();
    let requested = real(asked);
    listed
        .split("\0\0")
        .filter_map(|record| {
            let mut fields = record.split('\0');
            let worktree = fields.next()?.strip_prefix("worktree ")?;
            (!fields.any(|field| field == "bare" || field.starts_with("prunable")))
                .then(|| worktree.to_string())
        })
        .find(|candidate| requested.is_some() && real(candidate) == requested)
        .ok_or_else(|| {
            Failure::invalid(
                "worktreePath must be one of the project's git worktrees. ocean_worktree_list shows them.",
            )
        })
}

/// The base a worktree gets when none is named: the remote's default branch,
/// else the checkout's own branch.
fn default_base(root: &str) -> Result<String, Failure> {
    if let Some(remote) = ocean_git::worktrees::primary_remote(root)
        && let Ok(Some(branch)) = ocean_git::launch::default_branch(root, &remote)
    {
        return Ok(format!("{remote}/{branch}"));
    }
    let unreadable = || {
        Failure::failed(
            "Could not read the project's current branch for the new worktree. No thread was created. Retry, or pass workspaceStrategy.",
        )
    };
    // Not peeled: a branch whose tip object is missing still resolves, so only
    // an unborn HEAD exits 1.
    let commit = git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]);
    let missing = |stderr: &str| {
        stderr.lines().any(|line| {
            let line = line.to_lowercase();
            line.starts_with("fatal: not a git repository")
                || line.starts_with("fatal: gitfile does not point to a valid repository")
        })
    };
    match commit {
        Some((1, _, _)) => return Ok("HEAD".to_string()),
        Some((_, _, stderr)) if missing(&stderr) => return Ok("HEAD".to_string()),
        Some((0, _, _)) => {}
        _ => return Err(unreadable()),
    }
    // symbolic-ref skips the index, so a held index lock cannot change this.
    match git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Some((1, _, _)) => Ok("HEAD".to_string()),
        Some((0, stdout, _)) if !stdout.trim().is_empty() => Ok(stdout.trim().to_string()),
        _ => Err(unreadable()),
    }
}

/// What to do about a base or branch the project cannot give a worktree.
fn hint(problem: &str, strategy: &Value) -> String {
    if problem.starts_with("Git cannot use the repository") {
        return "Fix the repository's Git configuration, or use workspaceStrategy: {type: \"root\"}."
            .to_string();
    }
    if problem.ends_with("is not a Git repository.") {
        return "Use workspaceStrategy: {type: \"root\"}, or pass the projectId of a Git repository."
            .to_string();
    }
    if problem.contains("already exists in project") {
        return "Pass a branch name that does not exist yet, or omit branch to get a generated name."
            .to_string();
    }
    if problem.contains("cannot be created in project") {
        let branch = text(strategy, "branch");
        let sibling = branch.replace('/', "-");
        let such = if sibling == branch {
            String::new()
        } else {
            format!(", such as \"{sibling}\"")
        };
        return format!("Use a name that does not nest under or contain an existing branch{such}.");
    }
    let remote = if strategy["startFromOrigin"] == true {
        "; no remote of the project has it either."
    } else {
        ", or set startFromOrigin:true if it exists only on a remote."
    };
    format!("Pass a branch, tag, or commit that exists there{remote}")
}

fn refusal(problem: &str, strategy: &Value) -> Failure {
    Failure::invalid(format!(
        "{problem} No thread was created. {}",
        hint(problem, strategy)
    ))
}

/// One launch at a time looks at its caller's group and may make one.
static GROUPING: Mutex<()> = Mutex::new(());

/// A thread title as a group name: one line, within the limit, never empty.
fn group_name(title: &str) -> String {
    let spaced = title
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let cut: String = spaced.graphemes(true).take(80).collect();
    match cut.trim() {
        "" => "Thread group".to_string(),
        name => name.to_string(),
    }
}

/// Whether thread lists show the thread by itself, so it may share a group.
fn can_group(thread: &Value) -> bool {
    let lineage = &thread["lineage"];
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && lineage["workflowStep"] != true
        && thread["delegatedFrom"].is_null()
        && thread["workflowRun"].is_null()
}

/// Puts a thread its caller just launched in the caller's group, making one
/// when the caller has none, while Thread groups is on.
fn group_with_caller(call: &Call<'_>, thread_id: &str) {
    if call.mcp.setting("threadGroupsEnabled") != true {
        return;
    }
    let _one = GROUPING.lock().unwrap_or_else(PoisonError::into_inner);
    let parent_id = call.caller.thread_id.as_str();
    let Ok(Some(parent)) = shell(call, parent_id) else {
        return;
    };
    if !can_group(&parent) {
        return;
    }
    let set = |id: &str, command_id: String, group: &Value, expected: &Value| {
        dispatch(
            call,
            json!({
                "type": "thread.group.set",
                "commandId": command_id,
                "threadId": id,
                "group": group,
                "expectedGroup": expected,
            }),
        )
        .inspect_err(|error| eprintln!("grouping a launched thread failed: {}", error.message))
        .is_ok()
    };
    let fresh = || uuid::Uuid::new_v4();
    let mut made = None;
    let mut group = parent["group"].clone();
    if group.is_null() {
        group = json!({ "id": fresh().to_string(), "name": group_name(text(&parent, "title")) });
        let claimed = set(
            parent_id,
            format!("spawn-group:launch:{}", fresh()),
            &group,
            &Value::Null,
        );
        if claimed {
            made = Some(group.clone());
        } else {
            // The user changed the caller's group first; the new thread follows.
            group = shell(call, parent_id)
                .ok()
                .flatten()
                .map_or(Value::Null, |parent| parent["group"].clone());
            if group.is_null() {
                return;
            }
        }
    }
    let joined = set(
        thread_id,
        format!("spawn-group:child:{thread_id}"),
        &group,
        &Value::Null,
    );
    if let Some(made) = made.filter(|_| !joined) {
        set(
            parent_id,
            format!("spawn-group:undo:{}", fresh()),
            &Value::Null,
            &made,
        );
    }
}

struct Plan {
    input: Value,
    server: Map<String, Value>,
    message_id: String,
    replaying: bool,
}

/// Everything Node settles before it accepts a launch.
fn plan(call: &Call<'_>, arguments: &Value) -> Result<Plan, Failure> {
    let caller = caller(call)?;
    assert_live(call, &caller)?;
    let caller_mode = text(&caller, "runtimeMode").to_string();
    let interaction = interaction_mode(
        text(&caller, "interactionMode"),
        arguments["interactionMode"].as_str(),
    )?;
    let inherited = runtime_mode(&caller_mode, arguments["runtimeMode"].as_str(), None)?;
    let review = match arguments["reviewPullRequest"].as_str() {
        None => None,
        Some(url) => {
            if !call.caller.capabilities.contains("pull-requests") {
                return Err(Failure::orchestrator(
                    "capability_denied",
                    "A review thread requires pull request access.",
                ));
            }
            Some(from_url(url.trim()).map_err(|_| {
                Failure::invalid("Pass a recognized pull request URL in reviewPullRequest.")
            })?)
        }
    };
    // A retry with the same key replays the first launch: the ids derive from
    // the caller and the key.
    let key = arguments["clientRequestId"].as_str().map(str::trim);
    let command_id = match key {
        None => format!("mcp:{}", uuid::Uuid::new_v4()),
        Some(key) => keyed_command_id(&call.caller.credential_id, key),
    };
    let message = arguments["message"]
        .as_str()
        .filter(|message| !message.trim().is_empty());
    let attachments = arguments["attachments"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let generate_title = arguments["generateTitle"] == true;
    if generate_title && message.is_none() && attachments.is_empty() {
        return Err(Failure::invalid(
            "Title generation requires a message or attachments. No thread was created.",
        ));
    }
    if !arguments["outputSchema"].is_null() {
        return Err(Failure::invalid(
            "Ocean cannot do this yet: a launch with outputSchema. No thread was created.",
        ));
    }
    if attachments
        .iter()
        .any(|attachment| !attachment_claims::is_pending(attachment))
    {
        return Err(Failure::invalid(
            "A new thread accepts only pending attachment uploads.",
        ));
    }
    let asked = &arguments["workspaceStrategy"];
    let asked = (!asked.is_null()).then(|| asked.clone());
    let scratch = arguments["scratch"] == true;
    if scratch && (!arguments["projectId"].is_null() || asked.is_some()) {
        return Err(Failure::invalid(
            "scratch:true picks its own project and folder; omit projectId and workspaceStrategy.",
        ));
    }
    let project_id = if scratch {
        crate::managed_folders::answer(call.state, "projects.ensureScratch", &json!({}))
            .map(|answer| text(&answer, "projectId").to_string())
            .map_err(|error| Failure::failed(text(&error, "message")))?
    } else {
        arguments["projectId"].as_str().map_or_else(
            || text(&caller, "projectId").to_string(),
            |id| id.trim().to_string(),
        )
    };
    // A retry keeps the model it started with and skips the checks only a new
    // launch needs, which the project may no longer pass.
    let launched = match key {
        None => None,
        Some(_) => shell(call, &command_id)?.filter(|thread| thread["deletedAt"].is_null()),
    };
    let replaying = launched.is_some();
    if launched
        .as_ref()
        .is_some_and(|thread| thread["projectId"] != project_id.as_str())
    {
        return Err(Failure::invalid(
            "A launch retry must use the original project.",
        ));
    }
    let existing = asked
        .as_ref()
        .is_some_and(|strategy| strategy["type"] == "existing_worktree");
    let project = if replaying && !existing {
        None
    } else {
        Some(
            projects::project(call, &project_id)?
                .ok_or_else(|| Failure::invalid("The project was not found."))?,
        )
    };
    let root = project
        .as_ref()
        .map(|project| text(project, "workspaceRoot").to_string());

    let mut strategy = asked;
    if let Some(wanted) = strategy.as_mut() {
        if wanted["type"] == "existing_worktree"
            && let Some(root) = &root
        {
            wanted["worktreePath"] =
                json!(project_worktree(root, text(wanted, "worktreePath").trim())?);
        } else if wanted["type"] == "worktree" && wanted["baseRef"].is_null() {
            if replaying {
                wanted["baseRef"] = json!("HEAD");
            } else if let Some(root) = &root {
                wanted["baseRef"] = json!(default_base(root)?);
            }
        }
        if let Some(fields) = wanted.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
    }

    let providers = models::providers(call);
    let mut selection = models::decoded(&arguments["modelSelection"]);
    if !replaying && !selection.is_null() {
        let folder = strategy
            .as_ref()
            .filter(|strategy| strategy["type"] == "existing_worktree")
            .and_then(|strategy| strategy["worktreePath"].as_str())
            .or(root.as_deref());
        let instance = text(&selection, "instanceId").to_string();
        let provider = models::provider(&providers, &instance)
            .map(|provider| models::with_workspace_models(provider, folder));
        let held = if caller["modelSelection"]["instanceId"] == instance.as_str() {
            &caller["modelSelection"]["options"]
        } else {
            &Value::Null
        };
        models::refuse_agent_mode(&caller_mode, &selection["options"], provider.as_ref(), held)?;
        if let Some(provider) = &provider {
            selection = models::selection(provider, &selection)?;
        }
    }

    // Settings hold what a new thread is launched with.
    let saved = Settings::new(&call.state.settings.snapshot().settings);
    // An omitted startFromOrigin follows the new-worktree setting, or a stale
    // local branch silently becomes the base.
    if !replaying
        && let Some(strategy) = strategy.as_mut()
        && strategy["type"] == "worktree"
        && strategy["startFromOrigin"].is_null()
    {
        strategy["startFromOrigin"] = saved.for_project(&project_id, "newWorktreesStartFromOrigin");
    }
    if !replaying
        && let Some(strategy) = strategy
            .as_ref()
            .filter(|strategy| strategy["type"] == "worktree")
        && let Some(project) = &project
    {
        let checked = Project {
            id: project_id.clone(),
            title: text(project, "title").to_string(),
            root: text(project, "workspaceRoot").to_string(),
            scripts: project["scripts"].clone(),
            folders: project["trackedFolders"].clone(),
        };
        launch_worktree::check_base(&checked, strategy)
            .map_err(|problem| refusal(&problem, strategy))?;
    }

    let model = launched
        .as_ref()
        .map(|thread| thread["modelSelection"].clone())
        .or_else(|| (!selection.is_null()).then(|| selection.clone()))
        .unwrap_or_else(|| caller["modelSelection"].clone());
    let instance = text(&model, "instanceId");
    let mut mode = inherited;
    if !replaying {
        if !saved.instance_enabled(&project_id, instance) {
            return Err(Failure::invalid(format!(
                "Provider instance \"{instance}\" is disabled for project {project_id}."
            )));
        }
        let supported = models::provider(&providers, instance)
            .map(|provider| &provider["supportedRuntimeModes"])
            .unwrap_or(&Value::Null);
        mode = runtime_mode(
            &mode,
            arguments["runtimeMode"].as_str(),
            Some((instance, supported)),
        )?;
    }

    let title = text(arguments, "title").trim();
    let mut input = json!({
        "commandId": command_id,
        "threadId": command_id,
        "projectId": project_id,
        "title": first_line(title).unwrap_or(title),
        "modelSelection": model,
        "runtimeMode": mode,
        "interactionMode": interaction,
        "workspaceStrategy": strategy.unwrap_or_else(|| json!({ "type": "root" })),
        "creationSource": "mcp",
    });
    if generate_title {
        input["generateTitle"] = json!(true);
    }
    // A blank message is no message: clients that fill every field send "".
    if message.is_some() || !attachments.is_empty() {
        input["initialMessage"] = json!({
            "messageId": command_id,
            "senderThreadId": caller["id"],
            "text": arguments["message"].as_str().unwrap_or_default(),
            "attachments": attachments,
        });
    }
    let mut server = Map::new();
    if !generate_title {
        server.insert("titleRenamed".into(), json!(true));
    }
    if let Some(review) = review {
        server.insert("reviewPullRequest".into(), review);
    }
    // A worker gets its caller's tools as they are now.
    if !caller["toolOverrides"].is_null() {
        server.insert("toolOverrides".into(), caller["toolOverrides"].clone());
    }
    server.insert("launchedFrom".into(), json!({ "threadId": caller["id"] }));
    Ok(Plan {
        input,
        server,
        message_id: command_id,
        replaying,
    })
}

const NOTICE_WAIT_MS: u64 = 24 * 60 * 60 * 1000;

/// For `notifyOnCompletion`: one message to the caller once the launch's first
/// run and the work it delegated end. Best effort: a restart or any error drops
/// it. Stable ids make a launch retry's second notice a replay.
fn notify_when_ended(
    call: &Call<'_>,
    runtime: &tokio::runtime::Handle,
    wait: Value,
    link: String,
) -> Result<(), Failure> {
    let engine = chat(call)?.engine.clone();
    let database = call.state.db_path.clone().ok_or_else(operation)?;
    let caller = call.caller.thread_id.clone();
    runtime.spawn(async move {
        let thread_id = text(&wait, "threadId").to_string();
        let run_id = text(&wait, "runId").to_string();
        let Ok(waited) = engine.wait_for_thread(wait).await else {
            return;
        };
        let run = waited
            .get("resultRun")
            .filter(|run| !run.is_null())
            .unwrap_or(&waited["run"]);
        if waited["timedOut"] == true || run.is_null() {
            return;
        }
        let status = outcome(run).as_str().unwrap_or_default().to_string();
        // An archived or deleted caller is not woken.
        let open = crate::storage::Store::open(&database)
            .ok()
            .and_then(|store| {
                store
                    .read_thread_shells(Some(std::slice::from_ref(&caller)), false)
                    .ok()
            })
            .and_then(|mut shells| shells.pop())
            .is_some_and(|shell| shell["archivedAt"].is_null() && shell["deletedAt"].is_null());
        if !open {
            return;
        }
        let key = format!("here:{thread_id}:{run_id}");
        let ended = match status.as_str() {
            "completed" | "failed" => status.as_str(),
            "cancelled" | "interrupted" => "cancelled",
            _ => "unknown",
        };
        let notice = json!({
            "type": "message.dispatch",
            "commandId": format!("server:launch-notice:{key}"),
            "threadId": caller,
            "messageId": format!("message:launch-notice:{key}"),
            "text": format!(
                "The thread you launched, {link}, ended: {status}. Read it with ocean_thread_read threadId {thread_id}."
            ),
            "notification": {
                "source": { "kind": "system", "launchedThreadId": thread_id },
                "threads": [{ "threadId": thread_id }],
                "outcome": ended,
                "summary": format!("Launched thread {status}"),
            },
            "attachments": [],
            "dispatchMode": { "type": "queue_after_active" },
            "createdBy": "agent",
            "creationSource": "server",
        });
        if let Err(error) = engine.dispatch(notice) {
            eprintln!("telling a thread its launch ended failed: {error}");
        }
    });
    Ok(())
}

fn run(call: &Call<'_>, arguments: &Value, runtime: &tokio::runtime::Handle) -> Outcome {
    let Plan {
        input,
        server,
        message_id,
        replaying,
    } = plan(call, arguments)?;
    if crate::project_clones::blocks(text(&input, "projectId")) {
        return Err(operation());
    }
    let mut launched = chat(call)?
        .launch_for_agent(&call.state.settings, &input, server)
        .map_err(|error| {
            // Node says why only for what the agent can act on.
            eprintln!("an agent's launch failed: {}", text(&error, "message"));
            operation()
        })?;
    if let Some(preparation) = launched.preparation.take() {
        launch_worktree::schedule(Arc::clone(call.state), runtime.clone(), preparation);
    }
    let thread_id = launched.thread_id;
    // A retry leaves the thread's group to the user.
    if !replaying && !launched.resumed {
        group_with_caller(call, &thread_id);
    }
    let (_, records) = store(call)?
        .read_thread_snapshot(&thread_id)
        .map_err(|_| operation())?
        .ok_or_else(operation)?;
    let run = records["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|run| run["userMessageId"] == message_id.as_str());
    let thread = &records["thread"];
    // Node answers with the run as accepted; a retry with the run as it is now.
    let status = match launched
        .run_status
        .filter(|_| !replaying && !launched.resumed)
    {
        Some(accepted) => json!(accepted),
        None => run.map_or(Value::Null, |run| run["status"].clone()),
    };
    let link = thread_link(&call.mcp.environment_id, &thread_id, text(thread, "title"));
    if arguments["notifyOnCompletion"] == true
        && let Some(run) = run
    {
        let wait = json!({
            "projectId": thread["projectId"],
            "threadId": thread_id,
            "runId": run["id"],
            "timeoutMs": NOTICE_WAIT_MS,
            "untilDelegatedWorkSettled": true,
        });
        notify_when_ended(call, runtime, wait, link.clone())?;
    }
    Ok(json!({
        "threadId": thread_id,
        "link": link,
        "projectId": thread["projectId"],
        "modelSelection": thread["modelSelection"],
        "runId": run.map_or(Value::Null, |run| run["id"].clone()),
        "status": status,
    }))
}

pub(super) async fn launch(call: &Call<'_>, arguments: &Value) -> Outcome {
    let runtime = tokio::runtime::Handle::current();
    let state = Arc::clone(call.state);
    let mcp = Arc::clone(call.mcp);
    let caller = call.caller.clone();
    let headers = call.headers.clone();
    let arguments = arguments.clone();
    // Git runs and the writer is waited for, so this leaves the request's task.
    tokio::task::spawn_blocking(move || {
        let call = Call {
            state: &state,
            mcp: &mcp,
            caller: &caller,
            headers: &headers,
        };
        run(&call, &arguments, &runtime)
    })
    .await
    .map_err(|_| operation())?
}
