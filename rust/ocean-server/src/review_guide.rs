//! Writing a pull request's review guide: a model reads the change in a scratch
//! checkout and lays out a tour of it (`PullRequestReviewGuideService.ts`).
//! GitHub only.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use ocean_git::status::commit::Call;
use serde_json::{Value, json};
use tokio::runtime::Handle;

use crate::{
    chat, pr_projects, pr_service, repo_identity, review_guide_text as text, state::AppState, time,
};

const OPERATION: &str = "generateReviewGuide";
const FETCH_LIMIT: Duration = Duration::from_secs(5 * 60);

/// A guide being written, or the last one that failed, by `host/repo#number`.
struct Run {
    /// Which claim this is, so a newer one is never overwritten.
    claim: u64,
    state: Value,
}

static RUNS: LazyLock<Mutex<(u64, HashMap<String, Run>)>> = LazyLock::new(Mutex::default);

fn runs() -> MutexGuard<'static, (u64, HashMap<String, Run>)> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The run of this pull request, or null.
pub(crate) fn run(host: &str, repository: &str, number: u64) -> Value {
    runs()
        .1
        .get(&key(host, repository, number))
        .map_or(Value::Null, |run| run.state.clone())
}

fn key(host: &str, repository: &str, number: u64) -> String {
    format!(
        "{}/{}#{number}",
        host.to_lowercase(),
        repository.to_lowercase()
    )
}

/// Why a guide could not be written, as a person is told.
struct Failed(String);

impl From<ocean_git::status::review::Failed> for Failed {
    fn from(error: ocean_git::status::review::Failed) -> Self {
        Failed(error.detail.clone())
    }
}

/// A pull request operation's error.
fn refused(operation: &str, detail: impl Into<String>) -> Value {
    pr_service::operation_error(operation, &detail.into())
}

fn said(error: &Value) -> Failed {
    Failed(
        error["detail"]
            .as_str()
            .unwrap_or("The review guide could not be written.")
            .to_string(),
    )
}

/// What one guide is being written from.
struct Job {
    state: Arc<AppState>,
    reference: Value,
    project: pr_projects::Project,
    identity: repo_identity::Identity,
    detail: Value,
    head_sha: String,
    number: u64,
}

/// `pullRequests.generateReviewGuide`, and what `write_pull_request_guides`
/// starts: the stored guide, the run, and whether this call started it.
pub(crate) fn generate(state: &Arc<AppState>, reference: &Value) -> Result<Value, Value> {
    let settings = state.settings.snapshot().settings;
    if settings["reviewGuidesEnabled"] != true {
        return Err(refused(
            OPERATION,
            "Review guides are off. Turn them on in Settings → Source control & issues.",
        ));
    }
    let number = reference["number"].as_u64().unwrap_or_default();
    let asked = |key: &str| {
        let text = reference[key].as_str().unwrap_or_default().trim();
        text.to_lowercase()
    };
    // A guide is written from this project's own checkout.
    let own = pr_projects::list(state, reference["projectId"].as_str(), None).map_err(|_| {
        refused(
            "reviewGuide",
            "Could not identify this pull request's host.",
        )
    })?;
    let project = own.into_iter().find(|project| {
        project
            .repository
            .eq_ignore_ascii_case(&asked("repository"))
            && (reference["host"].is_null() || project.host == asked("host"))
    });
    let identity = project
        .as_ref()
        .and_then(|project| repo_identity::resolve(state, &project.workspace_root));
    let (Some(project), Some(identity)) = (project, identity) else {
        let exists = pr_projects::list(state, reference["projectId"].as_str(), None)
            .is_ok_and(|projects| !projects.is_empty());
        return Err(if exists {
            refused(
                OPERATION,
                "Guides are written from this project's checkout, and this pull request is in another repository. Write it from a project that is a checkout of that repository.",
            )
        } else {
            refused(
                "reviewGuide",
                "Could not identify this pull request's host.",
            )
        });
    };
    pr_service::forget(Some(reference));
    let detail = pr_service::answer(state, "pullRequests.detail", reference)?;
    let stored = pr_service::stored_guide(state, &project, number)?;
    let Some(head_sha) = detail["headSha"].as_str().map(str::to_string) else {
        return Err(refused(
            OPERATION,
            "This host did not report the pull request's head commit.",
        ));
    };
    // Read again, so a stale click cannot replace a newer head's run.
    let latest = pr_service::answer(state, "pullRequests.detail", reference)?;
    if latest["headSha"] != head_sha.as_str() {
        return Err(refused(
            OPERATION,
            "The pull request changed while the guide was starting. Try again.",
        ));
    }
    let run_key = key(&project.host, &project.repository, number);
    let running = json!({"_tag": "Running", "headSha": head_sha, "startedAt": time::now_iso_utc()});
    let claim = {
        let mut runs = runs();
        if let Some(existing) = runs.1.get(&run_key)
            && existing.state["_tag"] == "Running"
            && existing.state["headSha"] == head_sha.as_str()
        {
            return Ok(
                json!({"guide": stored, "run": existing.state, "currentHeadSha": head_sha,
                             "started": false}),
            );
        }
        runs.0 += 1;
        let claim = runs.0;
        let run = Run {
            claim,
            state: running.clone(),
        };
        runs.1.insert(run_key.clone(), run);
        claim
    };
    let job = Job {
        state: Arc::clone(state),
        reference: reference.clone(),
        project,
        identity,
        detail,
        head_sha: head_sha.clone(),
        number,
    };
    let runtime = Handle::current();
    // It takes minutes, so it gets its own thread and leaves the workers free.
    std::thread::spawn(move || {
        let outcome = job.write(&runtime, &run_key, claim);
        let mut runs = runs();
        if runs.1.get(&run_key).is_none_or(|run| run.claim != claim) {
            return;
        }
        match outcome {
            Ok(()) => {
                runs.1.remove(&run_key);
            }
            Err(Failed(detail)) => {
                eprintln!("review guide generation failed for {run_key}: {detail}");
                let failed = json!({"_tag": "Failed", "headSha": job.head_sha,
                                    "failedAt": time::now_iso_utc(), "detail": detail});
                runs.1.insert(
                    run_key,
                    Run {
                        claim,
                        state: failed,
                    },
                );
            }
        }
    });
    Ok(
        json!({"guide": stored, "run": running, "currentHeadSha": head_sha,
             "started": true}),
    )
}

/// The model a project's guides are written with: the guide's own if it can
/// read a checkout, else the source control writer, else any agent that can.
fn model(state: &AppState, settings: &Value, project_id: &str) -> Result<Value, Failed> {
    let state_dir = state.settings.state_dir().unwrap_or_default();
    pick_model(&state_dir, settings, project_id)
}

fn pick_model(state_dir: &Path, settings: &Value, project_id: &str) -> Result<Value, Failed> {
    let own = &settings["projectSettingsOverrides"][project_id];
    let value = |key: &str| own.get(key).unwrap_or(&settings[key]).clone();
    let instances = chat::instances(settings);
    let project_enabled = |id: &str| {
        own["providerInstances"][id]
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                instances
                    .iter()
                    .any(|instance| instance.enabled && instance.id == id)
            })
    };
    let is_text_generator = |id: &str| {
        settings["textGenerators"]
            .as_object()
            .is_some_and(|map| map.contains_key(id))
    };
    let investigates = |selection: &Value| {
        let id = instances_id(selection);
        !id.is_empty()
            && !is_text_generator(id)
            && project_enabled(id)
            && chat::text_provider(state_dir, settings, id).is_some()
    };
    let writer = || {
        Some(value("sourceControlWriterModelSelection"))
            .filter(|chosen| {
                chosen["instanceId"].as_str().is_some_and(|id| {
                    project_enabled(id)
                        && (is_text_generator(id)
                            || chat::text_provider(state_dir, settings, id).is_some())
                })
            })
            .unwrap_or_else(|| match value("textGenerationModelSelection") {
                Value::Null => json!({"instanceId": "codex", "model": "gpt-6-luna",
                                      "options": [{"id": "reasoningEffort", "value": "low"}]}),
                chosen => chosen,
            })
    };
    Some(value("reviewGuideModelSelection"))
        .filter(investigates)
        .or_else(|| Some(writer()).filter(investigates))
        .or_else(|| {
            instances
                .iter()
                .find(|instance| instance.enabled && project_enabled(&instance.id))
                .map(|instance| {
                    let model = if instance.driver == "codex" {
                        chat::DEFAULT_CODEX_MODEL
                    } else {
                        "claude-sonnet-5"
                    };
                    json!({"instanceId": instance.id, "model": model})
                })
        })
        .ok_or_else(|| {
            Failed("Review guides need a coding agent that can read the checkout. None is ready. Pick Codex or Claude as the review guide model in Settings → Source control & issues.".into())
        })
}

fn instances_id(selection: &Value) -> &str {
    selection["instanceId"].as_str().unwrap_or_default()
}

/// Runs Git in `cwd` and answers its output.
fn git(cwd: &str, operation: &str, args: &[&str]) -> Result<String, Failed> {
    Ok(Call::new(operation, cwd, args).stdout()?)
}

fn fetch(cwd: &str, remote: &str, reference: &str) -> Result<(), Failed> {
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, reference];
    let mut call = Call::new("PullRequestReviewGuideService.fetch", cwd, &args);
    call.timeout = Some(FETCH_LIMIT);
    call.stdout()?;
    Ok(())
}

fn commit(cwd: &str, revision: &str) -> Result<String, Failed> {
    let named = format!("{revision}^{{commit}}");
    let found = git(
        cwd,
        "PullRequestReviewGuideService.resolveCommit",
        &["rev-parse", "--verify", &named],
    )?;
    Ok(found.trim().to_string())
}

/// The remote of this checkout that leads to the pull request's repository.
fn remote_of(cwd: &str, identity: &repo_identity::Identity) -> Result<String, Failed> {
    let names = git(
        cwd,
        "PullRequestReviewGuideService.listRemotes",
        &["remote"],
    )?;
    let preferred = identity.remote_name.as_str();
    let others = names
        .lines()
        .filter(|name| !name.is_empty() && *name != preferred);
    for name in std::iter::once(preferred).chain(others) {
        let listed = format!("remote.{name}.url");
        let asked: [&[&str]; 2] = [
            &["remote", "get-url", "--", name],
            &["config", "--get-all", &listed],
        ];
        let matches = asked.iter().any(|args| {
            git(cwd, "PullRequestReviewGuideService.remoteUrl", args).is_ok_and(|out| {
                let first = out.lines().next().unwrap_or_default().trim();
                repo_identity::without_credentials(first) == identity.remote_url
            })
        });
        if matches {
            return Ok(name.to_string());
        }
    }
    Err(Failed(
        "This project's checkout no longer has a remote for the pull request's repository.".into(),
    ))
}

/// A head commit, fetched if this checkout does not have it yet.
fn fetch_head(
    cwd: &str,
    remote: &str,
    number: u64,
    reported: &str,
    branch: &str,
) -> Result<String, Failed> {
    let sha = reported.to_ascii_lowercase();
    if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Failed(format!(
            "The host reported a head for #{number} that is not a commit hash."
        )));
    }
    let resolve = || -> Result<String, Failed> {
        let found = commit(cwd, &sha)?;
        if !found.starts_with(&sha) {
            return Err(Failed(format!(
                "{sha} names {found} here, a branch or tag rather than the commit."
            )));
        }
        Ok(found)
    };
    let fetched = |reference: &str| fetch(cwd, remote, reference).and_then(|()| resolve());
    let branch_ref = format!("refs/heads/{branch}");
    let pull_ref = format!("refs/pull/{number}/head");
    let mut failures = Vec::new();
    let mut tried = |source: &str, result: Result<String, Failed>| match result {
        Ok(found) => Some(found),
        Err(Failed(detail)) => {
            failures.push(format!("{source}: {detail}"));
            None
        }
    };
    if let Some(found) = tried("local objects", resolve()) {
        return Ok(found);
    }
    if matches!(sha.len(), 40 | 64)
        && let Some(found) = tried("the commit", fetched(&sha))
    {
        return Ok(found);
    }
    let from_branch = git(
        cwd,
        "PullRequestReviewGuideService.checkHeadBranch",
        &["check-ref-format", &branch_ref],
    )
    .and_then(|_| fetched(&branch_ref));
    if let Some(found) = tried(&format!("branch {branch}"), from_branch) {
        return Ok(found);
    }
    if let Some(found) = tried(&pull_ref, fetched(&pull_ref)) {
        return Ok(found);
    }
    Err(Failed(format!(
        "Could not find head {sha} of #{number}. {}",
        failures.join(" ")
    )))
}

/// The checkout inside a run's folder, spelt as Node spells it.
fn checkout_in(directory: &Path) -> String {
    format!("{}/checkout", directory.display())
}

fn directory_of(checkout: &str) -> &str {
    checkout.strip_suffix("/checkout").unwrap_or(checkout)
}

/// A diff as the person's settings cannot change it.
fn plain_diff<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ];
    args.extend(extra);
    args
}

/// The writer is given no shell, so what it would have asked Git is written out
/// beside the checkout. Answers the folder.
fn write_change(
    directory: &str,
    checkout: &str,
    base: &str,
    number: u64,
    stack: &[text::Layer],
) -> Result<String, Failed> {
    let folder = format!("{directory}/change");
    let unwritten = |error: std::io::Error| {
        eprintln!("review guide change files: {error}");
        Failed("Could not write out the change to read.".into())
    };
    std::fs::create_dir(&folder).map_err(unwritten)?;
    let range = format!("{base}...HEAD");
    let commits = format!("{base}..HEAD");
    let write = |name: &str, args: &[&str]| -> Result<(), Failed> {
        let mut call = Call::new("PullRequestReviewGuideService.writeChange", checkout, args)
            .limit(64 * 1024 * 1024);
        call.timeout = Some(Duration::from_secs(60));
        std::fs::write(format!("{folder}/{name}"), call.stdout()?).map_err(unwritten)
    };
    write("stat.txt", &plain_diff(&["--stat=200", &range]))?;
    write(
        "log.txt",
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--oneline",
            &commits,
        ],
    )?;
    write("diff.patch", &plain_diff(&[&range]))?;
    for layer in stack {
        if layer.number != number
            && let Some(head) = &layer.head_sha
        {
            write(
                &format!("layer-{}.diff", layer.number),
                &plain_diff(&["HEAD", head]),
            )?;
        }
    }
    Ok(folder)
}

/// Removes what a run made in the repository, however it ended.
struct Scratch<'a> {
    workspace: &'a str,
    base_ref: String,
    directory: Option<PathBuf>,
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        if let Some(directory) = &self.directory {
            let checkout = checkout_in(directory);
            let removed =
                ocean_git::worktrees::remove_worktree(self.workspace, &checkout, true, false);
            if let Err(error) = removed {
                eprintln!(
                    "removing a review guide's checkout failed: {}",
                    error.detail
                );
            }
            if let Err(error) = std::fs::remove_dir_all(directory)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("removing a review guide's folder failed: {error}");
            }
        }
        let args = ["update-ref", "-d", &self.base_ref];
        if let Err(Failed(detail)) = git(
            self.workspace,
            "PullRequestReviewGuideService.dropBaseRef",
            &args,
        ) {
            eprintln!("removing a review guide's base ref failed: {detail}");
        }
    }
}

fn random_name() -> Result<String, Failed> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| Failed(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Folder that scratch checkouts go in.
fn checkout_parent(state: &AppState, settings: &Value) -> Result<PathBuf, Failed> {
    let usual = Path::new(&state.settings.state_dir().unwrap_or_default())
        .parent()
        .map(|home| home.join("worktrees").to_string_lossy().into_owned())
        .unwrap_or_default();
    let chosen = settings["worktreesDirectory"].as_str().unwrap_or_default();
    ocean_git::worktrees::resolve_worktrees_directory(chosen, &usual)
        .map(PathBuf::from)
        .ok_or_else(|| {
            Failed("The worktree location must be an absolute folder on this machine, not a drive root. Change it in Settings → Worktrees.".into())
        })
}

impl Job {
    fn stack_layers(&self, cwd: &str, remote: &str) -> Vec<text::Layer> {
        // A stack that cannot be read is a pull request on its own.
        let Ok(stack) = pr_service::answer(&self.state, "pullRequests.stack", &self.reference)
        else {
            return Vec::new();
        };
        stack["layers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|layer| {
                let number = layer["number"].as_u64().unwrap_or_default();
                let head_sha = if number == self.number {
                    Some(self.head_sha.clone())
                } else {
                    layer["headSha"].as_str().and_then(|sha| {
                        let branch = layer["headBranch"].as_str().unwrap_or_default();
                        fetch_head(cwd, remote, number, sha, branch)
                            .map_err(|Failed(detail)| {
                                eprintln!("review guide could not read layer #{number}: {detail}");
                            })
                            .ok()
                    })
                };
                text::Layer {
                    number,
                    title: layer["title"].as_str().unwrap_or_default().to_string(),
                    state: layer["state"].as_str().unwrap_or_default().to_string(),
                    head_sha,
                }
            })
            .collect()
    }

    fn write(&self, runtime: &Handle, run_key: &str, claim: u64) -> Result<(), Failed> {
        let state = &self.state;
        let workspace = self.project.workspace_root.as_str();
        let activity = pr_service::answer(state, "pullRequests.activity", &self.reference)
            .map_err(|error| said(&error))?;
        let settings = state.settings.snapshot().settings;
        let selection = model(state, &settings, &self.project.id)?;
        let base_branch = self.detail["baseBranch"].as_str().unwrap_or_default();
        let parent = checkout_parent(state, &settings)?;
        let remote = remote_of(workspace, &self.identity)?;
        // Reject names that are refspec operators before fetching them.
        git(
            workspace,
            "PullRequestReviewGuideService.checkBaseBranch",
            &["check-ref-format", "--branch", base_branch],
        )?;
        if base_branch.starts_with('+') || base_branch.contains(':') {
            return Err(Failed(
                "The pull request's base branch name is not one git can fetch.".into(),
            ));
        }
        // `FETCH_HEAD` is shared, so each run keeps its base under its own name.
        let base_ref = format!("refs/ocean/review-guide/{}/base", random_name()?);
        let mut scratch = Scratch {
            workspace,
            base_ref: base_ref.clone(),
            directory: None,
        };
        fetch(
            workspace,
            &remote,
            &format!("+refs/heads/{base_branch}:{base_ref}"),
        )?;
        let base_tip = commit(workspace, &base_ref)?;
        let head_branch = self.detail["headBranch"].as_str().unwrap_or_default();
        let head = fetch_head(workspace, &remote, self.number, &self.head_sha, head_branch)?;
        let stack = self.stack_layers(workspace, &remote);

        let unusable = |error: std::io::Error| {
            eprintln!("review guide checkout folder: {error}");
            Failed(format!(
                "Could not use the worktree location {}. Check that its drive is available and writable, or change it in Settings → Worktrees.",
                parent.display()
            ))
        };
        std::fs::create_dir_all(&parent).map_err(unusable)?;
        let directory = parent.join(format!("review-guide-{}", &random_name()?[..12]));
        std::fs::create_dir(&directory).map_err(unusable)?;
        let checkout = checkout_in(&directory);
        scratch.directory = Some(directory);
        let args = [
            // A link the change commits stays a plain file, so reading it goes
            // nowhere else.
            "-c",
            "core.symlinks=false",
            "worktree",
            "add",
            "--detach",
            "--quiet",
            "--",
            &checkout,
            &head,
        ];
        let mut add = Call::new(
            "PullRequestReviewGuideService.addWorktree",
            workspace,
            &args,
        );
        add.timeout = Some(FETCH_LIMIT);
        // Only read, so the repository's hooks would just slow or fail it.
        ocean_git::hooks::without_hooks(workspace, || add.stdout())??;
        let merge_base = merge_base_for_review(
            &checkout,
            &base_tip,
            &head,
            self.detail["state"] == "merged",
        )?;
        let change = write_change(
            directory_of(&checkout),
            &checkout,
            &merge_base,
            self.number,
            &stack,
        )?;

        let settled = text::settled_review(&activity);
        let own = &settings["projectSettingsOverrides"][self.project.id.as_str()];
        let instructions = own
            .get("reviewGuideInstructions")
            .unwrap_or(&settings["reviewGuideInstructions"]);
        let prompt = text::prompt(&text::Change {
            directory: &change,
            number: self.number,
            title: self.detail["title"].as_str().unwrap_or_default(),
            description: self.detail["body"].as_str().unwrap_or_default(),
            base_branch,
            base_commit: &merge_base,
            settled_review: &settled,
            instructions: instructions.as_str(),
            stack: &stack,
        });
        let diff = self.read_change(&checkout, &merge_base)?;
        let chat = state
            .chat
            .as_ref()
            .ok_or_else(|| Failed("No provider can write text.".into()))?;
        let request = json!({
            "cwd": checkout,
            "modelSelection": selection,
            "threadSource": "review_guide",
            "investigate": {"projectCwd": workspace, "readableDirectory": change},
        });
        let reply = runtime
            .block_on(chat.engine.generate_text(&request, &prompt, text::SCHEMA))
            .map_err(Failed)?;
        let stops = text::normalize(&reply, &diff)
            .ok_or_else(|| Failed("The model returned invalid structured output.".into()))?;
        let guide = json!({
            "headSha": self.head_sha,
            "generatedAt": time::now_iso_utc(),
            "modelSelection": selection,
            "stops": stops,
        });
        // Held while writing, so a newer claim cannot take over in between.
        let runs = runs();
        if runs.1.get(run_key).is_none_or(|run| run.claim != claim) {
            return Ok(());
        }
        self.store(guide.to_string())
    }

    fn read_change(&self, checkout: &str, base: &str) -> Result<text::Diff, Failed> {
        read_change_at(checkout, base)
    }

    fn store(&self, guide: String) -> Result<(), Failed> {
        let lost = |error: String| {
            eprintln!("storing a review guide failed: {error}");
            Failed("The review guide could not be written.".into())
        };
        let chat = self
            .state
            .chat
            .as_ref()
            .ok_or_else(|| lost("no database".into()))?;
        let host = self.project.host.to_lowercase();
        let repository = self.project.repository.to_lowercase();
        let number = i64::try_from(self.number).unwrap_or_default();
        chat.writer
            .run(move |database| {
                database.execute(
                    "INSERT INTO pull_request_review_guides (host, repository, number, guide_json)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (host, repository, number)
                     DO UPDATE SET guide_json = excluded.guide_json",
                    (host, repository, number, guide),
                )
            })
            .map_err(|error| lost(error.to_string()))?
            .map_err(|error| lost(error.to_string()))?;
        Ok(())
    }
}

/// Follows first parents from `base_tip` past every commit in `rev_list`.
fn commit_before_landing(rev_list: &str, base_tip: &str) -> String {
    let mut first_parents = HashMap::new();
    for line in rev_list.lines() {
        let mut parts = line.split(' ');
        if let Some(commit) = parts.next()
            && !commit.is_empty()
        {
            first_parents.insert(commit, parts.next());
        }
    }
    let mut commit = base_tip;
    while let Some(Some(parent)) = first_parents.get(commit) {
        if parent.is_empty() {
            break;
        }
        commit = parent;
    }
    commit.to_string()
}

/// A head landed by a merge commit is already in the base branch, so measure
/// from the base branch's last commit without it (skipped on shallow clones).
fn merge_base_for_review(
    checkout: &str,
    base_tip: &str,
    head: &str,
    is_merged: bool,
) -> Result<String, Failed> {
    let merge_base_with = |revision: &str| {
        git(
            checkout,
            "PullRequestReviewGuideService.mergeBase",
            &["merge-base", revision, "HEAD"],
        )
        .map(|out| out.trim().to_string())
    };
    let merge_base = merge_base_with(base_tip)?;
    if !is_merged || merge_base != head {
        return Ok(merge_base);
    }
    let shallow = git(
        checkout,
        "PullRequestReviewGuideService.isShallowRepository",
        &["rev-parse", "--is-shallow-repository"],
    );
    if shallow.map(|s| s.trim() != "false").unwrap_or(true) {
        return Ok(merge_base);
    }
    let range = format!("HEAD..{base_tip}");
    let args = ["rev-list", "--parents", "--ancestry-path", &range];
    let call = Call::new(
        "PullRequestReviewGuideService.commitsSinceHead",
        checkout,
        &args,
    )
    .limit(64 * 1024 * 1024);
    let Ok(rev_list) = call.stdout() else {
        return Ok(merge_base);
    };
    let before = commit_before_landing(&rev_list, base_tip);
    Ok(merge_base_with(&before).unwrap_or(merge_base))
}

fn read_change_at(checkout: &str, base: &str) -> Result<text::Diff, Failed> {
    let range = format!("{base}...HEAD");
    let diff = |extra: &[&str]| {
        let mut args = vec![
            "-c",
            "core.quotePath=false",
            "diff",
            "--ignore-submodules=none",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        args.extend(extra);
        args.push(&range);
        let mut call = Call::new("PullRequestReviewGuideService.readChange", checkout, &args)
            .limit(64 * 1024 * 1024);
        call.timeout = Some(Duration::from_secs(60));
        call.stdout()
    };
    let names = diff(&["--name-only", "-z"])?;
    let patch = diff(&[
        "--unified=0",
        "--inter-hunk-context=0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ])?;
    Ok(text::parse_change(&names, &patch))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git_test(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn read_change_includes_hidden_submodule_and_skips_unchanged_lines_between_edits() {
        let root = std::env::temp_dir().join(format!(
            "ocean-rg-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sub = root.join("sub");
        let main = root.join("main");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&main).unwrap();

        git_test(&sub, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(sub.join("s.txt"), "v1\n").unwrap();
        git_test(&sub, &["add", "s.txt"]);
        git_test(&sub, &["commit", "--quiet", "-m", "v1"]);

        git_test(&main, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(main.join("gap.txt"), "a\nb\nc\n").unwrap();
        git_test(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                sub.to_str().unwrap(),
                "lib",
            ],
        );
        git_test(&main, &["add", "gap.txt"]);
        git_test(&main, &["commit", "--quiet", "-m", "base"]);

        std::fs::write(sub.join("s.txt"), "v2\n").unwrap();
        git_test(&sub, &["add", "s.txt"]);
        git_test(&sub, &["commit", "--quiet", "-m", "v2"]);
        let updated = git_test(&sub, &["rev-parse", "HEAD"]);
        git_test(&main.join("lib"), &["fetch", "--quiet", "origin"]);
        git_test(&main.join("lib"), &["checkout", "--quiet", &updated]);
        std::fs::write(main.join("gap.txt"), "A\nb\nC\n").unwrap();
        git_test(&main, &["add", "lib", "gap.txt"]);
        git_test(&main, &["commit", "--quiet", "-m", "update"]);

        git_test(&main, &["config", "diff.ignoreSubmodules", "all"]);
        git_test(&main, &["config", "diff.submodule", "log"]);
        git_test(&main, &["config", "diff.interHunkContext", "3"]);

        let diff = read_change_at(main.to_str().unwrap(), "HEAD~1")
            .unwrap_or_else(|Failed(detail)| panic!("read_change_at failed: {detail}"));
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            diff.files.contains(&"lib".to_string()),
            "expected hidden submodule lib in {:?}",
            diff.files
        );
        let reply = json!({
            "stops": [{
                "title": "Gap",
                "summary": "Two separate edits.",
                "attention": null,
                "excerpts": [{ "path": "gap.txt", "side": "new", "start": 2, "end": 2, "caption": "" }],
                "files": [],
                "notes": [],
                "questions": [],
            }]
        });
        let stops = text::normalize(&reply, &diff).expect("valid stop");
        assert!(
            stops[0]["excerpts"].as_array().unwrap().is_empty(),
            "unchanged line 2 between edits must not stay in excerpt: {stops:?}"
        );
    }

    #[test]
    fn pick_model_skips_project_disabled_review_guide_instance() {
        let settings = json!({
            "providerInstances": {
                "claudeAgent": { "driver": "claudeAgent", "enabled": true },
                "codex": { "driver": "codex", "enabled": true },
            },
            "reviewGuideModelSelection": { "instanceId": "claudeAgent", "model": "claude-sonnet-5" },
            "sourceControlWriterModelSelection": { "instanceId": "codex", "model": "gpt-6-luna" },
            "projectSettingsOverrides": {
                "proj-1": {
                    "providerInstances": {
                        "claudeAgent": { "enabled": false }
                    }
                }
            }
        });
        let chosen = pick_model(Path::new("."), &settings, "proj-1")
            .unwrap_or_else(|Failed(detail)| panic!("pick_model failed: {detail}"));
        assert_eq!(
            chosen["instanceId"], "codex",
            "must skip project-disabled claudeAgent, got {chosen}"
        );
    }

    #[test]
    fn commit_before_landing_walks_past_merge_commits() {
        let rev_list = "merge2 merge1 side2\nmerge1 base feature\n";
        assert_eq!(commit_before_landing(rev_list, "merge2"), "base");
        assert_eq!(commit_before_landing("", "base"), "base");
    }

    #[test]
    fn merge_base_for_review_measures_merged_pr_from_before_merge() {
        let root = std::env::temp_dir().join(format!(
            "ocean-rg-merge-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        git_test(&root, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git_test(&root, &["add", "base.txt"]);
        git_test(&root, &["commit", "--quiet", "-m", "base"]);
        let base_sha = git_test(&root, &["rev-parse", "HEAD"]);

        git_test(&root, &["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(root.join("feature.txt"), "feat\n").unwrap();
        git_test(&root, &["add", "feature.txt"]);
        git_test(&root, &["commit", "--quiet", "-m", "feature"]);
        let head_sha = git_test(&root, &["rev-parse", "HEAD"]);

        git_test(&root, &["checkout", "--quiet", "main"]);
        git_test(
            &root,
            &["merge", "--quiet", "--no-ff", "-m", "land", "feature"],
        );
        let main_sha = git_test(&root, &["rev-parse", "HEAD"]);
        git_test(&root, &["checkout", "--quiet", "--detach", &head_sha]);

        let found = merge_base_for_review(root.to_str().unwrap(), &main_sha, &head_sha, true)
            .unwrap_or_else(|Failed(detail)| panic!("merge_base_for_review failed: {detail}"));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(found, base_sha);
    }
}
