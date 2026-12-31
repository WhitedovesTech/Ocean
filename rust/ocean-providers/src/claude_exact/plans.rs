//! Questions, proposed plans and todo lists, as `ClaudeAdapter.ts` projects
//! them from `AskUserQuestion`, `ExitPlanMode`, `TodoWrite` and the task tools.

use std::{collections::BTreeMap, sync::Arc};

use serde_json::{Map, Value, json};

use super::{ActiveTool, ClaudeExactEmitter, DRIVER, TS, classify_tool};
use crate::ids;

/// One step of a Claude task list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub text: String,
    /// `pending`, `running` or `completed`.
    pub status: &'static str,
}

/// Tasks by id, in the order Claude numbers them.
pub type TaskList = Vec<(String, Task)>;

/// Reads the list Claude saved for this thread, if it can.
pub type TaskStore = Arc<dyn Fn() -> Option<TaskList> + Send + Sync>;

/// What a session knows about plans.
#[derive(Default)]
pub(super) struct Plans {
    /// Plan ids of this turn, by projected item.
    ids: BTreeMap<String, String>,
    /// The latest plan of each kind, which a new one supersedes.
    latest: BTreeMap<&'static str, Value>,
    tasks: Option<TaskList>,
    /// Whether the saved list was asked for, so it is read once.
    store_read: bool,
}

impl Plans {
    pub(super) fn start_turn(&mut self) {
        self.ids.clear();
    }
}

fn status_of(native: Option<&str>) -> Option<&'static str> {
    match native {
        Some("pending") => Some("pending"),
        Some("in_progress") => Some("running"),
        Some("completed") => Some("completed"),
        _ => None,
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn todo_steps(input: &Value) -> Vec<Value> {
    input["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, todo)| {
            let text = field(todo, "content")?;
            let status = status_of(todo["status"].as_str()).unwrap_or("pending");
            Some(json!({ "id": format!("todo-{index}"), "text": text, "status": status }))
        })
        .collect()
}

/// `Task #3 created successfully: <subject>`, all a subagent's result says.
fn created_from_text(result: &Value) -> Option<(String, String)> {
    let rest = result.as_str()?.strip_prefix("Task #")?;
    let (id, subject) = rest.split_once(" created successfully: ")?;
    (!id.is_empty() && !id.contains(char::is_whitespace))
        .then(|| (id.to_string(), subject.trim().to_string()))
}

fn upsert(tasks: &mut TaskList, id: String, task: Task) {
    match tasks.iter_mut().find(|(known, _)| *known == id) {
        Some((_, known)) => *known = task,
        None => tasks.push((id, task)),
    }
}

/// `applyClaudeTaskTool`: the list after a task tool, or `None` if unchanged.
fn apply_task_tool(
    tasks: &TaskList,
    name: &str,
    input: &Value,
    result: &Value,
) -> Option<TaskList> {
    if name == "TaskList" {
        let listed = result["tasks"].as_array()?;
        let mut next = TaskList::new();
        for task in listed {
            if let (Some(id), Some(text), Some(status)) = (
                field(task, "id"),
                field(task, "subject"),
                status_of(task["status"].as_str()),
            ) {
                let text = text.to_string();
                upsert(&mut next, id.to_string(), Task { text, status });
            }
        }
        return (!next.is_empty() || !tasks.is_empty()).then_some(next);
    }
    if name == "TaskCreate" {
        let created = &result["task"];
        let from_text = created_from_text(result);
        let id = field(created, "id")
            .map(String::from)
            .or_else(|| from_text.as_ref().map(|(id, _)| id.clone()))?;
        let text = field(created, "subject")
            .map(String::from)
            .or_else(|| from_text.map(|(_, subject)| subject))
            .or_else(|| field(input, "subject").map(String::from))?;
        let mut next = tasks.clone();
        upsert(
            &mut next,
            id,
            Task {
                text,
                status: "pending",
            },
        );
        return Some(next);
    }
    if name != "TaskUpdate"
        || result["success"] == false
        || result
            .as_str()
            .is_some_and(|text| !text.starts_with("Updated task #"))
    {
        return None;
    }
    let id = field(input, "taskId").or_else(|| field(result, "taskId"))?;
    let (_, task) = tasks.iter().find(|(known, _)| known == id)?;
    let mut next = tasks.clone();
    if input["status"] == "deleted" {
        next.retain(|(known, _)| known != id);
        return Some(next);
    }
    let changed = Task {
        text: field(input, "subject").map_or_else(|| task.text.clone(), String::from),
        status: status_of(input["status"].as_str()).unwrap_or(task.status),
    };
    if changed == *task {
        return None;
    }
    upsert(&mut next, id.to_string(), changed);
    Some(next)
}

/// `claudeUserInputQuestions`.
fn questions(input: &Value) -> Vec<Value> {
    input["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, record)| {
            let question = field(record, "question")?;
            let header = field(record, "header")
                .map_or_else(|| format!("Question {}", index + 1), String::from);
            let options: Vec<Value> = record["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let label = field(option, "label")?;
                    let mut entry = json!({
                        "label": label,
                        "description": field(option, "description").unwrap_or(label),
                    });
                    if option["preview"].is_string() {
                        entry["preview"] = option["preview"].clone();
                    }
                    Some(entry)
                })
                .collect();
            Some(json!({
                "id": question,
                "header": header,
                "question": question,
                "options": options,
                "multiSelect": record["multiSelect"] == true,
            }))
        })
        .collect()
}

impl ClaudeExactEmitter {
    pub(crate) fn set_task_store(&mut self, store: TaskStore) {
        self.task_store = Some(store);
    }

    /// The tool's row, if its own frame has not started one yet.
    pub(super) fn ensure_tool(&mut self, id: &str, name: &str, input: &Value) -> Vec<Value> {
        if self.active_tools.contains_key(id) {
            return Vec::new();
        }
        let (item_type, _) = classify_tool(name);
        let ordinal = self.resolve_ordinal(id);
        let tool = ActiveTool {
            tool_use_id: id.to_string(),
            tool_name: name.to_string(),
            ordinal,
            item_type,
            input: input.clone(),
            presentation: None,
            emitted_status: "running",
            streamed: false,
            owner: None,
        };
        let pair = self.build_tool_pair(&tool, "running", None, None, None, None, None);
        self.active_tools.insert(id.to_string(), tool);
        pair
    }

    /// The card of an `AskUserQuestion` call.
    pub(super) fn question_request(&mut self, tool_use_id: &str, input: &Value) -> Vec<Value> {
        let request_id =
            ids::runtime_request(DRIVER, &self.turn_id, tool_use_id, &self.host.next_uuid());
        let node_id = ids::approval_node(&request_id);
        let item_id = ids::approval_turn_item(&request_id);
        let ordinal = self.resolve_ordinal(&request_id);
        let native = json!({ "driver": DRIVER, "nativeId": tool_use_id, "strength": "strong" });
        vec![
            json!({
                "type": "node.updated",
                "driver": DRIVER,
                "node": {
                    "id": node_id,
                    "threadId": self.app_thread_id,
                    "runId": self.run_id,
                    "parentNodeId": format!("node:provider:{DRIVER}:native-item:{tool_use_id}"),
                    "rootNodeId": self.root_node_id,
                    "kind": "user_input_request",
                    "status": "waiting",
                    "countsForRun": false,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": native,
                    "runtimeRequestId": request_id,
                    "checkpointScopeId": null,
                    "startedAt": TS,
                    "completedAt": null
                }
            }),
            json!({
                "type": "runtime_request.updated",
                "driver": DRIVER,
                "runtimeRequest": {
                    "id": request_id,
                    "nodeId": node_id,
                    "providerTurnId": self.turn_id,
                    "nativeRequestRef": native,
                    "kind": "user_input",
                    "status": "pending",
                    "responseCapability": { "type": "live", "providerSessionId": self.session_id },
                    "createdAt": TS,
                    "resolvedAt": null
                }
            }),
            json!({
                "type": "turn_item.updated",
                "driver": DRIVER,
                "turnItem": {
                    "id": item_id,
                    "threadId": self.app_thread_id,
                    "runId": self.run_id,
                    "nodeId": node_id,
                    "providerThreadId": self.provider_thread_id,
                    "providerTurnId": self.turn_id,
                    "nativeItemRef": native,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": "waiting",
                    "title": null,
                    "startedAt": TS,
                    "completedAt": null,
                    "updatedAt": TS,
                    "type": "user_input_request",
                    "requestId": request_id,
                    "questions": questions(input)
                }
            }),
        ]
    }

    /// The plan `ExitPlanMode` carries.
    pub(super) fn proposed_plan(&mut self, tool_use_id: &str, input: &Value) -> Vec<Value> {
        let Some(markdown) = field(input, "plan") else {
            return Vec::new();
        };
        let markdown = markdown.to_string();
        let body = Map::from_iter([("markdown".to_string(), json!(markdown))]);
        self.plan_events(tool_use_id, "proposed_plan", "active", body, true)
    }

    pub(super) fn todo_plan(&mut self, tool_use_id: &str, input: &Value) -> Vec<Value> {
        let steps = todo_steps(input);
        self.todo_list(tool_use_id, steps)
    }

    /// The todo list after a task tool answered.
    pub(super) fn task_plan(&mut self, name: &str, input: &Value, result: &Value) -> Vec<Value> {
        if !matches!(name, "TaskCreate" | "TaskUpdate" | "TaskList") {
            return Vec::new();
        }
        let listed = name == "TaskList" && result["tasks"].is_array();
        let stored = (self.plans.tasks.is_none() && !self.plans.store_read && !listed)
            .then(|| self.task_store.as_ref().and_then(|store| store()))
            .flatten();
        self.plans.store_read = true;
        let known = self.plans.tasks.clone().or_else(|| stored.clone());
        let next =
            apply_task_tool(&known.clone().unwrap_or_default(), name, input, result).or(stored);
        let Some(next) = next else {
            self.plans.tasks = known;
            return Vec::new();
        };
        let steps: Vec<Value> = next
            .iter()
            .map(|(id, task)| {
                json!({ "id": format!("task-{id}"), "text": task.text, "status": task.status })
            })
            .collect();
        self.plans.tasks = Some(next);
        let item = format!("claude-tasks:{}", self.turn_id);
        self.todo_list(&item, steps)
    }

    fn todo_list(&mut self, native_item_id: &str, steps: Vec<Value>) -> Vec<Value> {
        let status = if steps.iter().all(|step| step["status"] == "completed") {
            "completed"
        } else {
            "active"
        };
        let body = Map::from_iter([("steps".to_string(), Value::Array(steps))]);
        self.plan_events(native_item_id, "todo_list", status, body, false)
    }

    fn plan_events(
        &mut self,
        native_item_id: &str,
        kind: &'static str,
        status: &str,
        body: Map<String, Value>,
        proposed: bool,
    ) -> Vec<Value> {
        let projection = format!("{kind}:{native_item_id}");
        let plan_id = match self.plans.ids.get(&projection) {
            Some(id) => id.clone(),
            None => {
                let uuid = self.host.next_uuid();
                let id = ids::plan(&self.app_thread_id, DRIVER, &self.run_id, &uuid);
                self.plans.ids.insert(projection.clone(), id.clone());
                id
            }
        };
        let node_id = ids::node_from_item(DRIVER, &projection);
        let native = json!({ "driver": DRIVER, "nativeId": native_item_id, "strength": "strong" });
        let ordinal = self.resolve_ordinal(&projection);
        let mut plan = json!({
            "id": plan_id,
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": node_id,
            "kind": kind,
            "status": status,
        });
        let mut item = json!({
            "id": ids::turn_item_from_item(DRIVER, &projection),
            "threadId": self.app_thread_id,
            "runId": self.run_id,
            "nodeId": node_id,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.turn_id,
            "nativeItemRef": native,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": null,
            "startedAt": TS,
            "completedAt": TS,
            "updatedAt": TS,
            "type": kind,
            "planId": plan_id,
        });
        if let (Some(plan), Some(item)) = (plan.as_object_mut(), item.as_object_mut()) {
            plan.extend(body.clone());
            item.extend(body);
            if proposed {
                item.insert("streaming".into(), json!(false));
            }
        }
        let mut out = Vec::new();
        if let Some(previous) = self.plans.latest.get(kind)
            && previous["id"] != plan["id"]
            && (previous["kind"] == "todo_list" || previous["status"] != "completed")
        {
            let mut superseded = previous.clone();
            superseded["status"] = json!("superseded");
            out.push(json!({ "type": "plan.updated", "driver": DRIVER, "plan": superseded }));
        }
        out.push(json!({
            "type": "node.updated",
            "driver": DRIVER,
            "node": {
                "id": node_id,
                "threadId": self.app_thread_id,
                "runId": self.run_id,
                "parentNodeId": self.root_node_id,
                "rootNodeId": self.root_node_id,
                "kind": if proposed { "plan" } else { "todo_list" },
                "status": "completed",
                "countsForRun": false,
                "providerThreadId": self.provider_thread_id,
                "providerTurnId": self.turn_id,
                "nativeItemRef": native,
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": TS,
                "completedAt": TS
            }
        }));
        out.push(json!({ "type": "plan.updated", "driver": DRIVER, "plan": plan }));
        out.push(json!({ "type": "turn_item.updated", "driver": DRIVER, "turnItem": item }));
        self.plans.latest.insert(kind, plan);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_task_tools_as_node_does() {
        let none = TaskList::new();
        let created = apply_task_tool(
            &none,
            "TaskCreate",
            &json!({ "subject": "Read" }),
            &json!({ "task": { "id": "1", "subject": "Read it" } }),
        )
        .unwrap_or_default();
        assert_eq!(
            created,
            [(
                "1".to_string(),
                Task {
                    text: "Read it".into(),
                    status: "pending"
                }
            )]
        );
        let told = apply_task_tool(
            &created,
            "TaskCreate",
            &json!({}),
            &json!("Task #2 created successfully: Change it"),
        )
        .unwrap_or_default();
        assert_eq!(told.len(), 2);
        let update = |input: Value| apply_task_tool(&told, "TaskUpdate", &input, &json!({}));
        assert_eq!(update(json!({ "taskId": "1", "status": "pending" })), None);
        let running = update(json!({ "taskId": "2", "status": "in_progress" }));
        assert_eq!(running.map(|list| list[1].1.status), Some("running"));
        let deleted = update(json!({ "taskId": "1", "status": "deleted" }));
        assert_eq!(deleted.map(|list| list.len()), Some(1));
        assert_eq!(
            update(json!({ "taskId": "9", "status": "completed" })),
            None
        );
    }
}
