//! The commands the server dispatches without an agent: thread creation and
//! thread state. `ocean-orchestrator` decides them.

use ocean_orchestrator::{Env, Ids, ProviderInfo, Providers, Refusal, Settings};
use rusqlite::Connection;
use serde_json::Value;

use crate::{
    orchestrator::SqlState,
    time,
    writer::{CommitCommandPlan, WriteFaultPoint, WriterError},
};

/// Returns whether a command type is handled directly by Package 06 without
/// requiring an agent/provider, terminal, Git/worktree, or remote integration.
pub fn command_family(command_type: &str) -> Option<&'static str> {
    match command_type {
        "thread.visit"
        | "thread.mark-unread"
        | "thread.metadata.update"
        | "thread.pin"
        | "thread.unpin"
        | "thread.pin.reorder"
        | "thread.active.reorder"
        | "thread.tag.set"
        | "thread.group.set"
        | "thread.tool-overrides.set" => Some("organization"),
        "thread.settle"
        | "thread.unsettle"
        | "thread.snooze"
        | "thread.unsnooze"
        | "thread.auto-settle.set"
        | "thread.archive"
        | "thread.unarchive" => Some("lifecycle"),
        "thread.create" | "thread.runtime-mode.set" | "thread.interaction-mode.set" => {
            Some("create_and_modes")
        }
        _ => None,
    }
}

pub fn command_thread_id(payload: &Value) -> Option<&str> {
    payload
        .get("threadId")
        .or_else(|| payload.get("targetThreadId"))
        .or_else(|| payload.get("parentThreadId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub struct DispatchContext {
    pub now_iso: String,
    pub now_ms: i64,
    pub thread_groups_enabled: bool,
    pub fault_point: Option<WriteFaultPoint>,
}

impl DispatchContext {
    pub fn from_system_clock(thread_groups_enabled: bool) -> Self {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let secs = (now_ms.max(0) / 1_000) as u64;
        let millis = (now_ms.max(0) % 1_000) as u32;
        Self {
            now_iso: time::format_iso_utc(secs, millis),
            now_ms,
            thread_groups_enabled,
            fault_point: None,
        }
    }

    pub fn fixed(iso: &str, thread_groups_enabled: bool) -> Option<Self> {
        let ms = parse_iso_to_millis(iso)?;
        let secs = (ms.max(0) / 1_000) as u64;
        let millis = (ms.max(0) % 1_000) as u32;
        Some(Self {
            now_iso: time::format_iso_utc(secs, millis),
            now_ms: ms,
            thread_groups_enabled,
            fault_point: None,
        })
    }
}

/// Events of these commands are numbered within their command.
struct NoRandomIds;

impl Ids for NoRandomIds {
    fn uuid_v4(&mut self) -> String {
        String::new()
    }

    fn uuid_v7(&mut self) -> String {
        String::new()
    }
}

struct NoProviders;

impl Providers for NoProviders {
    fn get(&self, _instance_id: &str) -> Option<ProviderInfo> {
        None
    }
}

fn reject(command_id: &str, command_type: &str, message: impl Into<String>) -> WriterError {
    WriterError::Rejected {
        command_id: command_id.to_string(),
        command_type: command_type.to_string(),
        message: message.into(),
    }
}

pub fn plan_dispatch_command(
    conn: &Connection,
    payload: &Value,
    ctx: &DispatchContext,
) -> Result<CommitCommandPlan, WriterError> {
    let field = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let command_id =
        field("commandId").ok_or_else(|| reject("missing", "unknown", "Missing commandId."))?;
    let command_type =
        field("type").ok_or_else(|| reject(command_id, "unknown", "Missing command type."))?;
    let thread_id = command_thread_id(payload).ok_or_else(|| {
        reject(
            command_id,
            command_type,
            format!("Command '{command_type}' is missing a valid threadId."),
        )
    })?;
    let not_implemented = || {
        reject(
            command_id,
            command_type,
            format!("Ocean cannot do this yet: '{command_type}'."),
        )
    };
    if command_family(command_type).is_none() {
        return Err(not_implemented());
    }
    // A first message needs a provider, which this entry point does not have.
    if payload.get("initialMessage").is_some_and(|v| !v.is_null()) {
        return Err(reject(
            command_id,
            command_type,
            "thread.create with initialMessage requires provider dispatch (not implemented yet).",
        ));
    }

    let settings = Settings {
        thread_groups_enabled: ctx.thread_groups_enabled,
        ..Settings::default()
    };
    let mut ids = NoRandomIds;
    let mut env = Env {
        now_ms: ctx.now_ms,
        ids: &mut ids,
        providers: &NoProviders,
        settings: &settings,
        live_sessions: &[],
        caller_limit: None,
    };
    let mut plan = match ocean_orchestrator::decide(&SqlState(conn), payload, &mut env) {
        Ok(plan) => plan,
        Err(Refusal::Rejected(message) | Refusal::Unrecorded(message)) => {
            return Err(reject(command_id, command_type, message));
        }
        Err(Refusal::NotSupported(what)) => {
            return Err(reject(
                command_id,
                command_type,
                format!("{what} is not implemented yet."),
            ));
        }
        Err(Refusal::State(error)) => return Err(WriterError::Sqlite(error.to_string())),
    };
    for (index, event) in plan.events.iter_mut().enumerate() {
        event.event_id = format!("ev:{command_id}:{index}");
    }

    Ok(CommitCommandPlan {
        command_id: command_id.to_string(),
        thread_id: thread_id.to_string(),
        command_type: command_type.to_string(),
        accepted_at: ctx.now_iso.clone(),
        events: plan.events,
        effects: plan.effects,
        cancel_unsettled_effects: plan.cancel_unsettled_effects,
        keep_stored_context_usage: plan.keep_stored_context_usage,
        fault_point: ctx.fault_point,
    })
}

/// Parses RFC 3339 / ISO-8601 UTC timestamps (`YYYY-MM-DDTHH:MM:SS(.sss)?Z`) to epoch milliseconds.
pub fn parse_iso_to_millis(input: &str) -> Option<i64> {
    let trimmed = input.trim();
    let without_z = trimmed.strip_suffix('Z')?;
    let (date, time_part) = without_z.split_once('T')?;
    let mut date_it = date.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    if date_it.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, frac) = match time_part.split_once('.') {
        Some((hms, frac)) => (hms, frac),
        None => (time_part, ""),
    };
    let mut hms_it = hms.split(':');
    let hour: i64 = hms_it.next()?.parse().ok()?;
    let minute: i64 = hms_it.next()?.parse().ok()?;
    let second: i64 = hms_it.next()?.parse().ok()?;
    if hms_it.next().is_some() || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let millis_str: String = frac.chars().take(3).collect();
    let mut padded = millis_str;
    while padded.len() < 3 {
        padded.push('0');
    }
    let millis: i64 = if frac.is_empty() {
        0
    } else {
        padded.parse().ok()?
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400_000 + (hour * 3_600 + minute * 60 + second) * 1_000 + millis)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}
