//! Background work between turns, ported from `ClaudeAdapter.ts`: the roster of
//! background commands a thread still has, and the frames a wake produces while
//! no turn is running, which the continuation turn replays.

use crate::notification::{Report, Work, notification};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use regex_lite::Regex;
use serde_json::{Map, Value};

const SLEEP_LITERAL: &str = r"\.?\d[\w.]*";

static SLEEP_START: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let duration =
        format!(r"(?:{SLEEP_LITERAL}|\$\(\([\d\s+*/%-]+\)\)|\$\{{\w+(?::?[-=]\d[\w.]*)?\}}|\$\w+)");
    let operand = format!(r#"(?:{duration}|"{duration}"|'{SLEEP_LITERAL}')"#);
    Regex::new(&format!(
        r"^[ \t\n]*sleep(?:[ \t]+{operand})+[ \t]*(?:$|;|&&|\n)"
    ))
    .ok()
});

static SLEEP_REPORT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]*(?:$|(?:date|echo|printf|true|:)(?:[ \t]|$))").ok());

/// A command that only sleeps and then at most prints a note is a timer the
/// agent set to check back, so the host shows the thread as waiting on it.
fn is_sleep_timer(command: &str) -> bool {
    let Some(start) = SLEEP_START.as_ref().and_then(|regex| regex.find(command)) else {
        return false;
    };
    split_timer_steps(&command[start.end()..]).is_some_and(|steps| {
        steps.iter().all(|step| {
            SLEEP_REPORT
                .as_ref()
                .is_some_and(|regex| regex.is_match(step))
        })
    })
}

/// Splits at unquoted `;`, `&&` and newlines; `None` when a step could run or
/// hide another command.
fn split_timer_steps(tail: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = tail.chars().collect();
    let mut steps = Vec::new();
    let mut step = String::new();
    let mut quote = None;
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        let next = chars.get(index + 1).copied();
        if quote == Some('\'') {
            if current == '\'' {
                quote = None;
            }
            step.push(current);
        } else if current == '\\' {
            step.push(current);
            step.push(next?);
            index += 1;
        } else if current == '`' || (current == '$' && next.is_some_and(|c| "({'\"".contains(c))) {
            return None;
        } else if quote == Some('"') {
            if current == '"' {
                quote = None;
            }
            step.push(current);
        } else if current == '\'' || current == '"' {
            quote = Some(current);
            step.push(current);
        } else if current == ';' || current == '\n' || (current == '&' && next == Some('&')) {
            steps.push(std::mem::take(&mut step));
            if current == '&' {
                index += 1;
            }
        } else {
            let redirect = next == Some('>') || (index > 0 && chars[index - 1] == '>');
            if (current == '&' && !redirect) || "|()<#".contains(current) {
                return None;
            }
            step.push(current);
        }
        index += 1;
    }
    if quote.is_some() {
        return None;
    }
    steps.push(step);
    Some(steps)
}

/// Opaque background tasks are listed here; subagents are tracked by their own lifecycle.
pub fn is_opaque_task(frame: &Value) -> bool {
    matches!(frame["task_type"].as_str(), Some("local_bash" | "mcp_task"))
}

pub fn is_subtype(frame: &Value, subtype: &str) -> bool {
    frame["type"].as_str() == Some("system") && frame["subtype"].as_str() == Some(subtype)
}

/// What a background task's launch call adds to its roster entry.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    pub command: String,
    pub item_id: String,
    pub source_thread_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct BackgroundState {
    /// Insertion order is the order the host shows.
    roster: Vec<(String, Map<String, Value>)>,
    /// `pendingBackgroundTasks` of the last published provider thread.
    pub published: Vec<Value>,
    /// Ids whose completion can still open a wake.
    wake_eligible: BTreeSet<String>,
    /// Notified ids whose wake has not been replayed yet.
    tombstones: BTreeSet<String>,
    tool_uses: BTreeMap<String, String>,
    /// Sleep timers, which the thread waits on.
    awaited: BTreeSet<String>,
    /// `Monitor` calls not yet tied to a task, and the tasks that are monitors.
    monitor_calls: BTreeSet<String>,
    monitors: BTreeSet<String>,
    pub buffer: Vec<Value>,
    /// The buffered wake began while a monitor ran.
    monitor_event: bool,
    /// Finished work a wake has yet to name: task, its report, the user turn.
    reports: Vec<(String, Report, u64)>,
    /// Tasks as last listed: Claude can drop one before saying it finished.
    last_known: BTreeMap<String, Map<String, Value>>,
    user_turns: u64,
    /// Notices that arrived during a turn: task, the turn, its roster entry.
    held: Vec<(String, String, Value)>,
    /// A continuation turn has been asked for and not yet started.
    pub wake_requested: bool,
}

fn task_entry(
    task_id: &str,
    task_type: Option<&str>,
    description: Option<&str>,
    tool_use_id: Option<&str>,
    launch: Option<Launch>,
) -> Map<String, Value> {
    let mut task = Map::new();
    if let Some(launch) = launch {
        task.insert("command".into(), launch.command.into());
        task.insert("itemId".into(), launch.item_id.into());
        task.insert("sourceThreadId".into(), launch.source_thread_id.into());
    }
    task.insert("taskId".into(), task_id.into());
    let kind = if task_type == Some("mcp_task") {
        "background_task"
    } else {
        "command"
    };
    task.insert("kind".into(), kind.into());
    if let Some(description) = description.filter(|text| !text.trim().is_empty()) {
        task.insert("description".into(), description.into());
    }
    if let Some(tool_use_id) = tool_use_id {
        task.insert("nativeItemId".into(), tool_use_id.into());
    }
    task
}

impl BackgroundState {
    fn in_roster(&self, task_id: &str) -> bool {
        self.roster.iter().any(|(id, _)| id == task_id)
    }

    fn is_known(&self, task_id: &str) -> bool {
        self.in_roster(task_id)
            || self.wake_eligible.contains(task_id)
            || self.tombstones.contains(task_id)
    }

    /// A `Monitor` call makes the task it starts a monitor rather than a command.
    pub fn track_monitor_calls(&mut self, frame: &Value) {
        let Some(blocks) = frame["message"]["content"].as_array() else {
            return;
        };
        for block in blocks {
            if block["type"] == "tool_use" && block["name"] == "Monitor" {
                if let Some(id) = block["id"].as_str() {
                    self.monitor_calls.insert(id.to_string());
                }
            } else if let Some(id) = block["tool_use_id"].as_str() {
                self.monitor_calls.remove(id);
            }
        }
    }

    /// The host stores each published task with what it adds, such as the run.
    /// Owed tasks are copied from that record, as Node's last thread is.
    pub fn adopt_stored(&mut self, stored: &[Value]) {
        let owed = self
            .published
            .iter_mut()
            .chain(self.held.iter_mut().map(|(_, _, task)| task));
        for task in owed {
            if let Some(record) = stored
                .iter()
                .find(|record| record["taskId"] == task["taskId"])
            {
                *task = record.clone();
            }
        }
    }

    /// A tool round's request carries every notice held so far.
    pub fn drop_held(&mut self, turn: &str) {
        self.held.retain(|(_, held_turn, _)| held_turn != turn);
    }

    /// A turn's result answers the notices held from other turns; its own
    /// still owe their wake.
    pub fn release_held(&mut self, turn: &str) {
        let held = std::mem::take(&mut self.held);
        for (task_id, held_turn, task) in held {
            if held_turn == turn {
                self.wake_eligible.insert(task_id.clone());
                self.held.push((task_id, held_turn, task));
            } else {
                self.wake_eligible.remove(&task_id);
            }
        }
    }

    /// Applies a roster frame. Returns true when the thread must be published.
    /// `turn` names the running one.
    pub fn apply(
        &mut self,
        frame: &Value,
        turn: Option<&str>,
        launch: impl Fn(&str) -> Option<Launch>,
    ) -> bool {
        let published = self.apply_frame(frame, turn, launch);
        for (id, task) in &self.roster {
            self.last_known.insert(id.clone(), task.clone());
        }
        published
    }

    fn apply_frame(
        &mut self,
        frame: &Value,
        turn: Option<&str>,
        launch: impl Fn(&str) -> Option<Launch>,
    ) -> bool {
        if is_subtype(frame, "background_tasks_changed") {
            let Some(listed) = frame["tasks"].as_array() else {
                return false;
            };
            let mut next = Vec::new();
            for entry in listed {
                let Some(task_id) = entry["task_id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                if !is_opaque_task(entry) {
                    continue;
                }
                let previous = self.roster.iter().find(|(id, _)| id == task_id);
                let tool_use_id = self.tool_uses.get(task_id).cloned().or_else(|| {
                    previous
                        .and_then(|(_, task)| Some(task.get("nativeItemId")?.as_str()?.to_string()))
                });
                let task = task_entry(
                    task_id,
                    entry["task_type"].as_str(),
                    entry["description"].as_str(),
                    tool_use_id.as_deref(),
                    tool_use_id.as_deref().and_then(&launch),
                );
                let mut merged = previous.map(|(_, task)| task.clone()).unwrap_or_default();
                merged.extend(task);
                next.push((task_id.to_string(), merged));
            }
            for (task_id, task) in &mut next {
                if self.monitors.contains(task_id.as_str()) {
                    task.insert("kind".into(), "monitor".into());
                }
            }
            self.wake_eligible
                .extend(next.iter().map(|(id, _)| id.clone()));
            self.roster = next;
            let listed: Vec<String> = self.roster.iter().map(|(id, _)| id.clone()).collect();
            self.awaited.retain(|id| listed.contains(id));
            return true;
        }
        if is_subtype(frame, "task_started") {
            if !is_opaque_task(frame) {
                return false;
            }
            let task_id = frame["task_id"].as_str().unwrap_or_default();
            let tool_use_id = frame["tool_use_id"].as_str().filter(|id| !id.is_empty());
            if let Some(tool_use_id) = tool_use_id {
                self.tool_uses
                    .insert(task_id.to_string(), tool_use_id.to_string());
            }
            if frame["is_backgrounded"].as_bool() == Some(false) {
                return false;
            }
            let mut task = task_entry(
                task_id,
                frame["task_type"].as_str(),
                frame["description"].as_str(),
                tool_use_id,
                tool_use_id.and_then(&launch),
            );
            if tool_use_id.is_some_and(|id| self.monitor_calls.remove(id)) {
                self.monitors.insert(task_id.to_string());
            }
            if self.monitors.contains(task_id) {
                task.insert("kind".into(), "monitor".into());
                if !self.roster.iter().any(|(id, old)| {
                    id == task_id && old.get("kind").is_some_and(|kind| kind == "monitor")
                }) {
                    self.awaited.insert(task_id.to_string());
                }
            }
            let timer = task
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(is_sleep_timer);
            match self.roster.iter_mut().find(|(id, _)| id == task_id) {
                Some((_, existing)) => {
                    if timer && !existing.contains_key("command") {
                        self.awaited.insert(task_id.to_string());
                    }
                    *existing = task;
                }
                None => {
                    if timer {
                        self.awaited.insert(task_id.to_string());
                    }
                    self.roster.push((task_id.to_string(), task));
                }
            }
            self.wake_eligible.insert(task_id.to_string());
            return true;
        }
        if is_subtype(frame, "task_notification") {
            let task_id = frame["task_id"].as_str().unwrap_or_default();
            self.tool_uses.remove(task_id);
            if let Some(turn) = turn
                && self.wake_eligible.contains(task_id)
            {
                let entry = self
                    .roster
                    .iter()
                    .find(|(id, _)| id == task_id)
                    .map(|(_, task)| Value::Object(task.clone()))
                    .or_else(|| {
                        self.published
                            .iter()
                            .find(|task| task["taskId"] == task_id)
                            .cloned()
                    });
                if let Some(entry) = entry {
                    self.held
                        .push((task_id.to_string(), turn.to_string(), entry));
                }
            }
            let listed = self.roster.iter().find(|(id, _)| id == task_id);
            let gone = self.last_known.remove(task_id);
            if let Some(task) = listed.map(|(_, task)| task).or(gone.as_ref()) {
                let text = |key: &str| task.get(key).and_then(Value::as_str);
                let work = match text("kind") {
                    Some("monitor") => Work::Monitor,
                    Some("background_task") => Work::BackgroundTask,
                    _ => Work::Command { exit_code: None },
                };
                let label = text("description").map(str::to_string);
                self.report(task_id, work, label, frame);
            }
            let before = self.roster.len();
            self.roster.retain(|(id, _)| id != task_id);
            self.awaited.remove(task_id);
            self.wake_eligible.remove(task_id);
            return before != self.roster.len();
        }
        false
    }

    /// The tasks to publish, and whether any of them only owes its wake.
    /// `subagents` are finished ones whose notice waits for the continuation.
    pub fn publish(&mut self, subagents: Vec<Value>) -> (Vec<Value>, bool) {
        let mut tasks: Vec<Value> = self
            .roster
            .iter()
            .map(|(id, task)| {
                let mut task = task.clone();
                if self.awaited.contains(id) {
                    task.insert("awaited".into(), Value::Bool(true));
                }
                Value::Object(task)
            })
            .collect();
        let listed = tasks.len();
        for task in &self.published {
            let Some(task_id) = task["taskId"].as_str() else {
                continue;
            };
            if !self.in_roster(task_id)
                && self.is_known(task_id)
                && !tasks.iter().any(|owed| owed["taskId"] == task["taskId"])
            {
                tasks.push(task.clone());
            }
        }
        for (task_id, _, task) in &self.held {
            if !self.in_roster(task_id)
                && self.is_known(task_id)
                && !tasks.iter().any(|owed| owed["taskId"] == task["taskId"])
            {
                tasks.push(task.clone());
            }
        }
        for agent in subagents {
            if !tasks.iter().any(|owed| owed["taskId"] == agent["taskId"]) {
                tasks.push(agent);
            }
        }
        let owes = tasks.len() > listed;
        self.published = tasks.clone();
        (tasks, owes)
    }

    pub fn stop_all(&mut self) {
        self.held.clear();
        self.roster.clear();
        self.published.clear();
        self.wake_eligible.clear();
        self.awaited.clear();
    }

    /// Remembers what a `task_notification` says finished.
    pub fn report(&mut self, task_id: &str, work: Work, label: Option<String>, frame: &Value) {
        let outcome = match frame["status"].as_str() {
            Some("completed") => "completed",
            Some("stopped") => "cancelled",
            _ => "failed",
        };
        let report = Report {
            work,
            label,
            outcome,
        };
        let turn = self.user_turns;
        match self.reports.iter_mut().find(|(id, _, _)| id == task_id) {
            Some(known) => (known.1, known.2) = (report, turn),
            None => self.reports.push((task_id.to_string(), report, turn)),
        }
    }

    /// A turn the user started: reports older than the one before it are done with.
    pub fn user_turn_started(&mut self) {
        self.user_turns += 1;
        let turns = self.user_turns;
        self.reports.retain(|(_, _, turn)| *turn + 1 >= turns);
    }

    /// The finished work a wake names, and what its last notice said.
    pub fn take_wake(&mut self) -> (Option<String>, Option<Value>) {
        let detail = self
            .buffer
            .iter()
            .filter(|frame| is_subtype(frame, "task_notification"))
            .filter_map(|frame| frame["summary"].as_str())
            .rfind(|summary| !summary.is_empty())
            .map(str::to_string);
        let mut reports: Vec<Report> = std::mem::take(&mut self.reports)
            .into_iter()
            .map(|(_, report, _)| report)
            .collect();
        // A recorded report names finished work, which outranks Monitor progress.
        if std::mem::take(&mut self.monitor_event) && reports.is_empty() && self.answers_a_task() {
            reports.push(Report {
                work: Work::Monitor,
                label: None,
                outcome: "updated",
            });
        }
        (detail, notification(&reports))
    }

    /// Whether the buffered wake's result, once known, is a task notice's.
    fn answers_a_task(&self) -> bool {
        self.buffer
            .iter()
            .skip_while(|frame| !is_subtype(frame, "init"))
            .filter(|frame| frame["type"] == "result")
            .find(|frame| {
                // A session task's empty result ends no turn.
                frame["origin"]["kind"] != "task-notification"
                    || frame["num_turns"] != 0
                    || frame["result"] != ""
            })
            .is_none_or(|frame| frame["origin"]["kind"] == "task-notification")
    }

    /// Whether a notification for this task opens a wake of the root agent.
    pub fn notification_owes_wake(&self, frame: &Value) -> bool {
        frame["owned_by_subagent"].as_bool() != Some(true)
            && frame["task_id"]
                .as_str()
                .is_some_and(|id| self.wake_eligible.contains(id))
    }

    /// Keeps a frame for the continuation turn and asks for one when the frame
    /// proves Claude began a wake.
    pub fn buffer_wake(&mut self, frame: &Value, subagent_notification: bool) {
        let kind = frame["type"].as_str().unwrap_or_default();
        let opaque_notification =
            is_subtype(frame, "task_notification") && self.notification_owes_wake(frame);
        let subagent_start = is_subtype(frame, "task_started") && !is_opaque_task(frame);
        let turn_start = is_subtype(frame, "init");
        let evidence = opaque_notification
            || subagent_notification
            || subagent_start
            || turn_start
            || matches!(kind, "assistant" | "user" | "result" | "rate_limit_event");
        if !evidence {
            return;
        }
        if turn_start && !self.buffer.iter().any(|entry| is_subtype(entry, "init")) {
            self.monitor_event = self.monitors.iter().any(|id| self.in_roster(id));
        }
        self.buffer.push(frame.clone());
        if opaque_notification {
            let task_id = frame["task_id"].as_str().unwrap_or_default().to_string();
            self.wake_eligible.remove(&task_id);
            self.tombstones.insert(task_id);
        }
        let native_reply = matches!(kind, "assistant" | "user")
            && frame["parent_tool_use_id"].is_null()
            && self
                .buffer
                .iter()
                .any(|entry| is_subtype(entry, "task_notification"));
        // A nested subagent's notice is evidence, but its owner answers it.
        let own_notice = subagent_notification && frame["spawn_depth"].as_i64() <= Some(1);
        if own_notice || native_reply || turn_start || kind == "result" {
            self.wake_requested = true;
        }
    }

    /// The continuation turn has replayed this notification; nothing is owed.
    pub fn wake_replayed(&mut self, task_id: &str) {
        self.tombstones.remove(task_id);
    }

    /// True when work has ended and still owes a wake turn not yet started.
    pub fn owes_background_wake(&self) -> bool {
        !self.tombstones.is_empty() || (!self.buffer.is_empty() && self.wake_requested)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tracks_mcp_task_as_opaque_background_task() {
        let frame = json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "export-task",
            "tool_use_id": "toolu_export",
            "description": "files/export",
            "task_type": "mcp_task",
        });
        assert!(is_opaque_task(&frame));
        let mut state = BackgroundState::default();
        assert!(state.apply(&frame, None, |_| None));
        assert_eq!(state.roster.len(), 1);
        assert_eq!(state.roster[0].0, "export-task");
        assert_eq!(state.roster[0].1["kind"], "background_task");
    }
}
