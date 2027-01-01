//! Claude's native subagents: the row in the parent thread and the child thread
//! their frames are projected into. Ported from `updateClaudeSubagentNode`.

use std::{collections::HashSet, sync::LazyLock};

use regex_lite::Regex;
use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::{ClaudeExactEmitter, DRIVER, TS, workflow};
mod members;
use crate::ids;
pub(super) use members::Member;

#[derive(Clone)]
pub(super) struct ClaudeSubagent {
    task_id: String,
    node_id: String,
    child_thread_id: String,
    child_root_node_id: String,
    thread_id: String,
    run_id: String,
    parent_node_id: String,
    root_node_id: String,
    provider_thread_id: String,
    provider_turn_id: String,
    turn_item_ordinal: u64,
    title: String,
    prompt: String,
    model: Option<String>,
    model_selection: Value,
    status: String,
    progress: Option<String>,
    result: Option<String>,
    /// A `local_workflow` task's phases and members.
    workflow: Option<Value>,
    /// The child thread as made, the parent of the members' threads.
    child_thread: Value,
    pub(super) next_child_ordinal: u64,
    result_ordinal: Option<u64>,
    last_reply: String,
    last_reply_message_id: Option<String>,
}

impl ClaudeSubagent {
    pub(super) fn is_running(&self) -> bool {
        self.status == "running"
    }

    pub(super) fn title(&self) -> &str {
        &self.title
    }

    pub(super) fn model(&self) -> Option<String> {
        self.model.clone()
    }

    pub(super) fn child_thread(&self) -> (&str, &str) {
        (&self.child_thread_id, &self.child_root_node_id)
    }
}

/// What a `task_*` frame changes. Absent fields keep their value.
#[derive(Default)]
pub(super) struct SubagentUpdate {
    pub status: String,
    pub progress: Option<String>,
    pub result: Option<String>,
    pub model: Option<String>,
    /// A frame that may carry a workflow snapshot or its totals.
    pub workflow_frame: Option<Value>,
    pub run_handles: Option<Value>,
}

static TOOLS_USED_NOTE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*<tools-used-before-summary>[^<]*</tools-used-before-summary>\s*").ok()
});
static HAND_BACK_FRAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\[Subagent hand-back\] The text below is the final report of a subagent [^\n]* The report follows:\n").ok()
});
static USAGE_TRAILER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)<usage>[^<]*</usage>\s*$").ok());
static AGENT_ID_TRAILER: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|\n)agentId: [\w-]+ \(use SendMessage with to: '[\w-]+'[^\n]*\)\s*$").ok()
});

fn strip(pattern: &LazyLock<Option<Regex>>, text: &str) -> String {
    pattern.as_ref().map_or_else(
        || text.to_string(),
        |regex| regex.replacen(text, 1, "").into_owned(),
    )
}

fn raw_result_text(value: &Value) -> String {
    let content = value.as_array().or_else(|| value["content"].as_array());
    let joined = content.map(|parts| {
        parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    joined
        .filter(|text| !text.is_empty())
        .or_else(|| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn normalize_result(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn thread_title(parent_title: &str, title: &str, prompt: &str, ordinal: usize) -> String {
    let Some(detail) = [title, prompt]
        .iter()
        .map(|text| text.trim())
        .find(|text| !text.is_empty())
    else {
        return format!("{parent_title} subagent {ordinal}");
    };
    if detail.encode_utf16().count() <= 72 {
        return detail.to_string();
    }
    let mut units = 0;
    let prefix: String = detail
        .graphemes(true)
        .take_while(|cluster| {
            units += cluster.encode_utf16().count();
            units <= 69
        })
        .collect();
    format!("{prefix}...")
}

impl ClaudeExactEmitter {
    pub(super) fn settle_notified_subagent(&mut self, task_id: &str, frame: &Value) -> Vec<Value> {
        let uuid = frame["uuid"].as_str().unwrap_or_default();
        if !self.subagents.contains_key(task_id) || !self.applied_outcomes.insert(uuid.to_string())
        {
            return Vec::new();
        }
        let status = match frame["status"].as_str() {
            Some("completed") => "completed",
            Some("stopped") => "cancelled",
            _ => "failed",
        };
        // A summary that only repeats the title is no report.
        let result = frame["summary"].as_str().filter(|text| {
            !text.is_empty()
                && self
                    .subagents
                    .get(task_id)
                    .is_some_and(|agent| agent.title != *text)
        });
        self.update_subagent(
            task_id,
            SubagentUpdate {
                status: status.to_string(),
                result: result.map(str::to_string),
                workflow_frame: Some(frame.clone()),
                ..SubagentUpdate::default()
            },
        )
    }

    pub(super) fn start_subagent(&mut self, frame: &Value) -> Vec<Value> {
        let text = |key: &str| frame[key].as_str().filter(|value| !value.is_empty());
        let task_id = text("task_id").unwrap_or_default().to_string();
        let tool_use_id = text("tool_use_id").unwrap_or_default().to_string();
        let (launch_prompt, launch_description, launch_model) = self
            .pending_agent_prompts
            .get(&tool_use_id)
            .cloned()
            .unwrap_or_default();
        let prompt = text("prompt").map_or(launch_prompt, str::to_string);
        let title = text("description").map_or(launch_description, str::to_string);
        if self.subagents.contains_key(&task_id) {
            return self.resume_subagent(&task_id, &tool_use_id, prompt);
        }
        let native_id = format!("task:{task_id}");
        let child_thread_id =
            ids::subagent_thread(DRIVER, &format!("{}:{task_id}", self.provider_thread_id));
        let workflow = (frame["task_type"] == workflow::TASK_TYPE)
            .then(|| {
                workflow::merge(
                    None,
                    workflow::Report {
                        name: text("workflow_name").map(str::trim),
                        message: Some(frame),
                        ..workflow::Report::default()
                    },
                )
            })
            .flatten()
            .map(|workflow| with_member_threads(workflow, &child_thread_id));
        let node_id = ids::node_from_item(DRIVER, &native_id);
        let launch_model = launch_model.map(|name| self.host.model_slug(&name));
        let turn_item_ordinal = self.resolve_ordinal(&format!("{native_id}:subagent"));
        let model_selection = json!({
            "instanceId": DRIVER,
            "model": launch_model.clone().unwrap_or_else(|| self.turn.model.clone()),
        });
        let mut agent = ClaudeSubagent {
            child_thread_id,
            workflow,
            child_thread: Value::Null,
            child_root_node_id: ids::node_from_item(DRIVER, &format!("{native_id}:thread-root")),
            thread_id: self.app_thread_id.clone(),
            run_id: self.run_id.clone(),
            parent_node_id: self
                .nested_owners
                .get(&tool_use_id)
                .and_then(|owner| self.subagents.get(owner))
                .map_or_else(|| self.root_node_id.clone(), |owner| owner.node_id.clone()),
            root_node_id: self.root_node_id.clone(),
            provider_thread_id: self.provider_thread_id.clone(),
            provider_turn_id: self.turn_id.clone(),
            turn_item_ordinal,
            title,
            prompt,
            model: launch_model,
            model_selection,
            status: "running".to_string(),
            progress: None,
            result: None,
            next_child_ordinal: 100,
            result_ordinal: None,
            last_reply: String::new(),
            last_reply_message_id: None,
            task_id: task_id.clone(),
            node_id,
        };
        self.turn_has_subagents = true;
        self.subagent_tool_uses.insert(tool_use_id, task_id.clone());
        agent.child_thread = self.child_app_thread(&agent);
        self.subagents.insert(task_id.clone(), agent.clone());

        let mut out = vec![json!({
            "type": "app_thread.created", "driver": DRIVER, "appThread": agent.child_thread,
        })];
        out.push(self.subagent_node(&agent));
        out.push(Self::subagent_row(&agent));
        out.push(Self::child_root_node(&agent));
        let prompt_id = format!("{native_id}:prompt");
        out.extend(self.child_message(&agent, &prompt_id, "user", &agent.prompt, 100));
        out.extend(self.workflow_members(&task_id));
        out.push(Self::subagent_item(&agent));
        out
    }

    /// The host sent a finished subagent more work: the same child thread and
    /// row continue, and the run that asked now owns it.
    fn resume_subagent(&mut self, task_id: &str, tool_use_id: &str, prompt: String) -> Vec<Value> {
        self.workflow_stops.remove(task_id);
        self.turn_has_subagents = true;
        self.subagent_tool_uses
            .insert(tool_use_id.to_string(), task_id.to_string());
        let run_id = self.run_id.clone();
        let provider_turn_id = self.turn_id.clone();
        let Some(agent) = self.subagents.get_mut(task_id) else {
            return Vec::new();
        };
        agent.run_id = run_id;
        agent.provider_turn_id = provider_turn_id;
        agent.prompt = prompt;
        agent.status = "running".to_string();
        agent.result = None;
        agent.progress = None;
        agent.result_ordinal = None;
        agent.last_reply.clear();
        agent.last_reply_message_id = None;
        agent.next_child_ordinal += 1;
        let agent = agent.clone();
        let mut out = vec![self.subagent_node(&agent)];
        out.push(Self::subagent_row(&agent));
        out.push(Self::child_root_node(&agent));
        let prompt_id = format!("task:{task_id}:prompt:{tool_use_id}");
        out.extend(self.child_message(
            &agent,
            &prompt_id,
            "user",
            &agent.prompt,
            agent.next_child_ordinal,
        ));
        out.push(Self::subagent_item(&agent));
        out
    }

    pub(super) fn update_subagent(&mut self, task_id: &str, update: SubagentUpdate) -> Vec<Value> {
        self.turn_has_subagents |= self.in_turn && self.subagents.contains_key(task_id);
        let Some(agent) = self.subagents.get_mut(task_id) else {
            return Vec::new();
        };
        // A settled subagent is not reopened by a late progress frame.
        if agent.status != "running" && update.status == "running" {
            return Vec::new();
        }
        let lifecycle = agent.status != update.status;
        agent.status = update.status;
        if update.workflow_frame.is_some() || update.run_handles.is_some() {
            // A Stop Claude refused ends nothing.
            let stop = self
                .workflow_stops
                .get(task_id)
                .filter(|stop| stop.accepted || agent.status == "cancelled");
            let merged = workflow::merge(
                agent.workflow.as_ref(),
                workflow::Report {
                    run_handles: update.run_handles,
                    failed_before_stop: stop.map(|stop| &stop.failed_before),
                    message: update.workflow_frame.as_ref(),
                    ..workflow::Report::default()
                },
            );
            if let Some(merged) = merged {
                agent.workflow = Some(with_member_threads(merged, &agent.child_thread_id));
            }
        }
        if update.progress.is_some() {
            agent.progress = update.progress;
        }
        let result = update.result.clone();
        if update.result.is_some() {
            agent.result = update.result;
        }
        if let Some(model) = update.model {
            agent.model_selection["model"] = json!(model);
            agent.model = Some(model);
        }
        // A settled report that the child already showed as its last reply is not repeated.
        let report = result.filter(|text| {
            !text.trim().is_empty()
                && !agent.is_running()
                && !(agent.status == "completed"
                    && normalize_result(&agent.last_reply) == normalize_result(text))
        });
        let report = report.map(|text| {
            let ordinal = agent.result_ordinal.unwrap_or_else(|| {
                agent.next_child_ordinal += 1;
                agent.next_child_ordinal
            });
            agent.result_ordinal = Some(ordinal);
            (text, ordinal)
        });
        let agent = agent.clone();
        let mut out = Vec::new();
        if !agent.is_running() {
            out.extend(self.end_child_calls(task_id, &agent.status));
        }
        if lifecycle {
            out.push(self.subagent_node(&agent));
        }
        out.push(Self::subagent_row(&agent));
        if lifecycle {
            out.push(Self::child_root_node(&agent));
        }
        out.extend(self.workflow_members(task_id));
        out.push(Self::subagent_item(&agent));
        if let Some((text, ordinal)) = report {
            let native_id = format!("task:{}:result", agent.task_id);
            out.extend(self.child_message(&agent, &native_id, "assistant", &text, ordinal));
        }
        out
    }

    /// Calls a settled subagent never finished.
    fn end_child_calls(&mut self, task_id: &str, outcome: &str) -> Vec<Value> {
        let status = if outcome == "cancelled" {
            "interrupted"
        } else {
            "failed"
        };
        let open: Vec<String> = self
            .active_tools
            .iter()
            .filter(|(_, tool)| {
                tool.owner.as_deref() == Some(task_id) && tool.emitted_status == "running"
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut out = Vec::new();
        for id in open {
            if let Some(tool) = self.active_tools.remove(&id) {
                self.ended_child_calls.insert(id.clone());
                out.extend(self.build_tool_pair(&tool, status, None, None, None, None, None));
            }
        }
        out
    }

    /// The launching call's result. A background launch only acknowledges; its
    /// notification settles the subagent instead.
    pub(super) fn settle_subagent(
        &mut self,
        task_id: &str,
        block: &Value,
        tool_use_result: Option<&Value>,
    ) -> Vec<Value> {
        let value = tool_use_result.unwrap_or(&block["content"]);
        let failed = block["is_error"].as_bool() == Some(true);
        let raw = raw_result_text(value);
        let launched = value["isAsync"] == true
            || value["status"] == "async_launched"
            || value["status"] == "remote_launched"
            || strip(&TOOLS_USED_NOTE, &raw).starts_with("Async agent launched successfully.");
        if launched && !failed {
            return Vec::new();
        }
        let report = strip(
            &AGENT_ID_TRAILER,
            &strip(&USAGE_TRAILER, &strip(&TOOLS_USED_NOTE, &raw)),
        );
        let unwrapped = strip(&HAND_BACK_FRAME, &report);
        let report = if unwrapped == report {
            report
        } else {
            unwrapped
                .split('\n')
                .map(|line| line.strip_prefix("  ").unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.update_subagent(
            task_id,
            SubagentUpdate {
                status: if failed { "failed" } else { "completed" }.to_string(),
                result: (!report.is_empty()).then_some(report),
                ..SubagentUpdate::default()
            },
        )
    }

    /// The first reply that names another model than the launch updates the row.
    pub(super) fn child_model(&mut self, task_id: &str, frame: &Value) -> Vec<Value> {
        let model = frame["message"]["model"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty() && *model != "<synthetic>")
            .map(|model| self.host.model_slug(model));
        match (model, self.subagents.get(task_id)) {
            (Some(model), Some(agent))
                if agent.is_running() && agent.model.as_ref() != Some(&model) =>
            {
                self.update_subagent(
                    task_id,
                    SubagentUpdate {
                        status: "running".to_string(),
                        model: Some(model),
                        ..SubagentUpdate::default()
                    },
                )
            }
            _ => Vec::new(),
        }
    }

    fn child_app_thread(&self, agent: &ClaudeSubagent) -> Value {
        let parent = &self.turn.app_thread;
        let named = agent.workflow.as_ref().map(|workflow| {
            let name = workflow["name"].as_str().unwrap_or(&agent.title);
            let name = if name.is_empty() { "Untitled" } else { name };
            format!("Workflow · {name}")
        });
        let title = thread_title(
            parent["title"].as_str().unwrap_or_default(),
            named.as_deref().unwrap_or(&agent.title),
            &agent.prompt,
            self.subagents.len(),
        );
        thread_under(
            parent,
            json!({
                "id": agent.child_thread_id,
                "title": title,
                "providerInstanceId": DRIVER,
                "modelSelection": agent.model_selection,
                "forkedFrom": { "type": "node", "nodeId": agent.node_id },
            }),
        )
    }

    fn completed_at(agent: &ClaudeSubagent) -> Value {
        if agent.is_running() {
            Value::Null
        } else {
            json!(TS)
        }
    }

    fn native_ref(agent: &ClaudeSubagent) -> Value {
        json!({ "driver": DRIVER, "nativeId": agent.task_id, "strength": "strong" })
    }

    fn subagent_node(&self, agent: &ClaudeSubagent) -> Value {
        let provider_turn_id = if self.in_turn {
            &self.turn_id
        } else {
            &agent.provider_turn_id
        };
        json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": agent.node_id,
                "threadId": agent.thread_id,
                "runId": agent.run_id,
                "parentNodeId": agent.parent_node_id,
                "rootNodeId": agent.root_node_id,
                "kind": "subagent",
                "status": agent.status,
                "countsForRun": false,
                "providerThreadId": agent.provider_thread_id,
                "providerTurnId": provider_turn_id,
                "nativeItemRef": Self::native_ref(agent),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": TS,
                "completedAt": Self::completed_at(agent),
            }
        })
    }

    fn child_root_node(agent: &ClaudeSubagent) -> Value {
        json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": agent.child_root_node_id,
                "threadId": agent.child_thread_id,
                "runId": null,
                "parentNodeId": null,
                "rootNodeId": agent.child_root_node_id,
                "kind": "root_turn",
                "status": agent.status,
                "countsForRun": false,
                "providerThreadId": null,
                "providerTurnId": null,
                "nativeItemRef": Self::native_ref(agent),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": TS,
                "completedAt": Self::completed_at(agent),
            }
        })
    }

    fn subagent_row(agent: &ClaudeSubagent) -> Value {
        let mut row = json!({
            "id": agent.node_id,
            "threadId": agent.thread_id,
            "runId": agent.run_id,
            "parentNodeId": agent.parent_node_id,
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": DRIVER,
            "providerInstanceId": DRIVER,
            "providerThreadId": null,
            "childThreadId": agent.child_thread_id,
            "nativeTaskRef": Self::native_ref(agent),
            "prompt": agent.prompt,
            "title": agent.title,
            "model": agent.model,
            "modelSelection": agent.model_selection,
            "result": agent.result,
            "status": agent.status,
            "startedAt": TS,
            "completedAt": Self::completed_at(agent),
            "updatedAt": TS,
        });
        if let Some(progress) = &agent.progress {
            row["progress"] = json!(progress);
        }
        if let Some(workflow) = &agent.workflow {
            row["workflow"] = workflow.clone();
        }
        json!({ "type": "subagent.updated", "driver": DRIVER, "subagent": row })
    }

    fn subagent_item(agent: &ClaudeSubagent) -> Value {
        let mut item = json!({
            "id": ids::turn_item_from_item(DRIVER, &format!("task:{}:subagent", agent.task_id)),
            "threadId": agent.thread_id,
            "runId": agent.run_id,
            "nodeId": agent.node_id,
            "providerThreadId": agent.provider_thread_id,
            "providerTurnId": agent.provider_turn_id,
            "nativeItemRef": Self::native_ref(agent),
            "parentItemId": null,
            "ordinal": agent.turn_item_ordinal,
            "status": agent.status,
            "title": agent.title,
            "startedAt": TS,
            "completedAt": Self::completed_at(agent),
            "updatedAt": TS,
            "type": "subagent",
            "subagentId": agent.node_id,
            "origin": "provider_native",
            "driver": DRIVER,
            "providerInstanceId": DRIVER,
            "childThreadId": agent.child_thread_id,
            "prompt": agent.prompt,
            "result": agent.result,
        });
        if let Some(progress) = &agent.progress {
            item["progress"] = json!(progress);
        }
        json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item })
    }

    /// A message and its item in the child thread.
    fn child_message(
        &self,
        agent: &ClaudeSubagent,
        native_id: &str,
        role: &str,
        text: &str,
        ordinal: u64,
    ) -> [Value; 2] {
        let script = (ordinal == 100).then(|| agent.workflow.is_some());
        conversation(Conversation {
            thread: &agent.child_thread_id,
            root_node: &agent.child_root_node_id,
            sender: Some(&agent.thread_id),
            // Only the first prompt says whether it is a workflow's script.
            script,
            native_id,
            role,
            text,
            ordinal,
        })
    }

    /// Thinking and reply text of a subagent's assistant frame.
    pub(super) fn child_assistant(&mut self, task_id: &str, frame: &Value) -> Vec<Value> {
        let uuid = frame["uuid"].as_str().unwrap_or_default().to_string();
        let blocks = frame["message"]["content"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        let thinking = blocks
            .iter()
            .filter(|block| block["type"] == "thinking")
            .filter_map(|block| block["thinking"].as_str())
            .filter(|text| !text.trim().is_empty());
        for (index, text) in thinking.enumerate() {
            let Some(agent) = self.subagents.get_mut(task_id) else {
                return out;
            };
            agent.next_child_ordinal += 1;
            let native_id = format!("{uuid}:thinking:{index}");
            out.push(json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": ids::turn_item_from_item(DRIVER, &native_id),
                    "threadId": agent.child_thread_id,
                    "runId": null,
                    "nodeId": agent.child_root_node_id,
                    "providerThreadId": null,
                    "providerTurnId": null,
                    "nativeItemRef": {
                        "driver": DRIVER, "nativeId": native_id, "strength": "strong"
                    },
                    "parentItemId": null,
                    "ordinal": agent.next_child_ordinal,
                    "type": "reasoning",
                    "title": "Thinking",
                    "text": text,
                    "streaming": false,
                    "status": "completed",
                    "startedAt": TS,
                    "completedAt": TS,
                    "updatedAt": TS,
                }
            }));
        }
        let reply: String = blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect();
        if !reply.is_empty()
            && let Some(agent) = self.subagents.get_mut(task_id)
        {
            agent.next_child_ordinal += 1;
            let ordinal = agent.next_child_ordinal;
            let message_id = frame["message"]["id"].as_str().map(str::to_string);
            if message_id.is_some() && message_id == agent.last_reply_message_id {
                agent.last_reply = format!("{}\n{reply}", agent.last_reply);
            } else {
                agent.last_reply = reply.clone();
            }
            agent.last_reply_message_id = message_id;
            let agent = agent.clone();
            out.extend(self.child_message(&agent, &uuid, "assistant", &reply, ordinal));
        }
        out
    }
}

/// Each workflow member has its own thread under the workflow's.
fn with_member_threads(mut workflow: Value, child_thread_id: &str) -> Value {
    for member in workflow["agents"].as_array_mut().into_iter().flatten() {
        let thread = ids::subagent_thread(
            DRIVER,
            &format!("{child_thread_id}:agent:{}", member["index"]),
        );
        member["childThreadId"] = json!(thread);
    }
    workflow
}

/// A Stop asked of a workflow, and which of its members had failed by then.
#[derive(Clone)]
pub(super) struct WorkflowStop {
    failed_before: HashSet<String>,
    accepted: bool,
}

impl ClaudeExactEmitter {
    /// Notes a Stop of the running workflow `task_id` of `thread`; false when
    /// there is none.
    pub(crate) fn request_workflow_stop(&mut self, task_id: &str, thread: &str) -> bool {
        let Some(agent) = self.subagents.get(task_id) else {
            return false;
        };
        let Some(workflow) = agent
            .workflow
            .as_ref()
            .filter(|_| agent.is_running() && agent.thread_id == thread)
        else {
            return false;
        };
        let failed_before = workflow::failed_attempts(workflow);
        self.workflow_stops
            .entry(task_id.to_string())
            .or_insert(WorkflowStop {
                failed_before,
                accepted: false,
            });
        true
    }

    /// Whether Claude took the Stop.
    pub(crate) fn answer_workflow_stop(&mut self, task_id: &str, accepted: bool) {
        if accepted {
            if let Some(stop) = self.workflow_stops.get_mut(task_id) {
                stop.accepted = true;
            }
        } else if self
            .workflow_stops
            .get(task_id)
            .is_some_and(|stop| !stop.accepted)
        {
            self.workflow_stops.remove(task_id);
        }
    }

    /// `task_progress`: a workflow takes its snapshot; other subagents their
    /// progress line.
    pub(super) fn subagent_progress(&mut self, frame: &Value) -> Vec<Value> {
        let task_id = frame["task_id"].as_str().unwrap_or_default();
        let progress = frame["description"].as_str().unwrap_or_default().trim();
        let is_workflow = self
            .subagents
            .get(task_id)
            .is_some_and(|agent| agent.workflow.is_some());
        let snapshot = workflow::has_snapshot(frame);
        if !snapshot && (progress.is_empty() || is_workflow) {
            return Vec::new();
        }
        self.update_subagent(
            task_id,
            SubagentUpdate {
                status: "running".to_string(),
                progress: (!progress.is_empty()).then(|| progress.to_string()),
                workflow_frame: Some(frame.clone()),
                ..SubagentUpdate::default()
            },
        )
    }

    /// A running workflow reports between turns too; only its row changes.
    pub(super) fn idle_workflow_progress(&mut self, frame: &Value) -> Vec<Value> {
        let task_id = frame["task_id"].as_str().unwrap_or_default();
        let running = self
            .subagents
            .get(task_id)
            .is_some_and(|agent| agent.workflow.is_some() && agent.is_running());
        if !running || !workflow::has_snapshot(frame) {
            return Vec::new();
        }
        let in_turn = self.turn_has_subagents;
        let out = self.subagent_progress(frame);
        self.turn_has_subagents = in_turn;
        // Of the workflow's own events only its row changes between turns.
        let own = self
            .subagents
            .get(task_id)
            .map(|agent| agent.node_id.clone());
        out.into_iter()
            .filter(|event| {
                let id = |path: &str| own.as_deref() == event[path]["id"].as_str();
                !id("node") && event["turnItem"]["subagentId"].as_str() != own.as_deref()
            })
            .collect()
    }

    /// A Workflow launch answers with where its run keeps its files.
    pub(super) fn workflow_launched(
        &mut self,
        task_id: &str,
        tool_use_result: Option<&Value>,
    ) -> Option<Vec<Value>> {
        let handles = workflow::run_handles(tool_use_result?)?;
        Some(self.update_subagent(
            task_id,
            SubagentUpdate {
                status: "running".to_string(),
                run_handles: Some(handles),
                ..SubagentUpdate::default()
            },
        ))
    }
}

/// A thread of `parent`'s subagent: `makeSubagentChildThread`.
fn thread_under(parent: &Value, own: Value) -> Value {
    let mut thread = parent.as_object().cloned().unwrap_or_default();
    for key in [
        "delegatedFrom",
        "launchedFrom",
        "handoff",
        "group",
        "historyOrigin",
    ] {
        thread.remove(key);
    }
    let mut made = json!({
        "createdBy": "agent",
        "creationSource": "provider",
        "titleRegeneration": null,
        "titleRenamed": false,
        "linkedPullRequest": null,
        "pullRequests": [],
        "issues": [],
        "activeProviderThreadId": null,
        "lineage": {
            "parentThreadId": parent["id"],
            "relationshipToParent": "subagent",
            "rootThreadId": parent["lineage"]["rootThreadId"],
        },
        "createdAt": TS,
        "updatedAt": TS,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "snoozedAt": null,
        "pinnedAt": null,
        "pinOrderKey": null,
        "autoSettleDisabledAt": null,
        "guestShare": null,
        "lastVisitedAt": null,
        "deletedAt": null,
    });
    if let (Value::Object(made), Value::Object(own)) = (&mut made, own) {
        made.extend(own);
    }
    if let Value::Object(made) = made {
        thread.extend(made);
    }
    Value::Object(thread)
}

struct Conversation<'a> {
    thread: &'a str,
    root_node: &'a str,
    /// Who sent a user message.
    sender: Option<&'a str>,
    script: Option<bool>,
    native_id: &'a str,
    role: &'a str,
    text: &'a str,
    ordinal: u64,
}

fn conversation(said: Conversation<'_>) -> [Value; 2] {
    let message_id = ids::message_from_item(DRIVER, said.native_id);
    let mut message = Map::new();
    let mut item = Map::new();
    for target in [&mut message, &mut item] {
        target.insert("threadId".into(), json!(said.thread));
        target.insert("runId".into(), Value::Null);
        target.insert("nodeId".into(), json!(said.root_node));
        target.insert("text".into(), json!(said.text));
    }
    message.insert("createdBy".into(), json!("agent"));
    message.insert("creationSource".into(), json!("provider"));
    message.insert("id".into(), json!(message_id));
    message.insert("role".into(), json!(said.role));
    message.insert("attachments".into(), json!([]));
    message.insert("streaming".into(), json!(false));
    message.insert("createdAt".into(), json!(TS));
    message.insert("updatedAt".into(), json!(TS));
    if let Value::Object(fields) = json!({
        "id": ids::turn_item_from_item(DRIVER, said.native_id),
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": { "driver": DRIVER, "nativeId": said.native_id, "strength": "strong" },
        "parentItemId": null,
        "ordinal": said.ordinal,
        "status": "completed",
        "title": null,
        "startedAt": TS,
        "completedAt": TS,
        "updatedAt": TS,
        "messageId": message_id,
    }) {
        item.extend(fields);
    }
    if said.role == "user" {
        if let Some(sender) = said.sender {
            message.insert("senderThreadId".into(), json!(sender));
            item.insert("senderThreadId".into(), json!(sender));
        }
        if let Some(script) = said.script {
            message.insert("workflowScript".into(), json!(script));
            item.insert("workflowScript".into(), json!(script));
        }
        item.insert("createdBy".into(), json!("agent"));
        item.insert("creationSource".into(), json!("provider"));
        item.insert("type".into(), json!("user_message"));
        item.insert("inputIntent".into(), json!("turn_start"));
        item.insert("attachments".into(), json!([]));
    } else {
        item.insert("type".into(), json!("assistant_message"));
        item.insert("streaming".into(), json!(false));
    }
    [
        json!({ "type": "message.updated", "driver": DRIVER, "message": message }),
        json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item }),
    ]
}
